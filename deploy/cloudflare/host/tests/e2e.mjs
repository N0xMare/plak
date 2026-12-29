// End-to-end hosted host test under workerd: the real Home, Tree and Line
// objects, a v14 wire client on Home's socket and a scripted OpenAI gateway.
// It creates a session, streams a prompt, stops a turn mid-stream, reconnects,
// spawns a child that submits, mails it, and waits for it.
import { Home, Tree as WorkerTree, Line as WorkerLine } from "./worker.mjs";
import { objectStub } from "./adapters.mjs";
import { readGatewayAccount, readGatewayAccounts, readGatewayStatus } from "./gateway.mjs";
import { runnerPresence } from "./src/home.mjs";

export { Home };

// What a deleted session must erase, read in the live activation without
// admitting the object again.
async function stored(ctx) {
    const tables = ctx.storage.sql.exec(
        "SELECT count(*) AS count FROM sqlite_schema WHERE substr(name,1,7)<>'sqlite_' AND substr(name,1,4)<>'_cf_'",
    ).one().count;
    return { tables, keys: (await ctx.storage.list()).size, alarm: await ctx.storage.getAlarm() };
}

// Every Line this isolate activated, by object name.
const lineNames = new Set();

// Sets the storage revision the object's next admission reads.
async function plantRevision(ctx, revision) {
    const bytes = new Uint8Array(8);
    new DataView(bytes.buffer).setBigUint64(0, BigInt(revision));
    ctx.storage.sql.exec("UPDATE cloud_admission SET schema_revision = ?", bytes.buffer);
    await ctx.storage.sync();
}

export class Tree extends WorkerTree {
    // Whether line facts wait before the tree applies them.
    #factsHeld = false;

    stored() { return stored(this.ctx); }

    /** Leaves the store at `revision`, with its alarm due in `ms`. */
    async testRefuse(revision, ms) {
        await plantRevision(this.ctx, revision);
        await this.ctx.storage.setAlarm(Date.now() + ms);
    }

    /** Stores the durable forget marker a deletion leaves. */
    async testForget() {
        this.ctx.storage.sql.exec("UPDATE coordinator_tree SET deleted = 'yes' WHERE singleton = 1");
        await this.ctx.storage.sync();
    }

    /** Every table row and storage key, as one comparable string. */
    async testContents() {
        const sql = this.ctx.storage.sql;
        const bytes = (_key, value) => (value instanceof ArrayBuffer ? [...new Uint8Array(value)] : value);
        const tables = [...sql.exec("SELECT name FROM sqlite_schema WHERE type='table'"
            + " AND substr(name,1,7)<>'sqlite_' AND substr(name,1,4)<>'_cf_' ORDER BY name")].map(row => row.name);
        const rows = tables.map(name => [name,
            [...sql.exec(`SELECT * FROM "${name}"`)].map(row => JSON.stringify(row, bytes)).sort()]);
        return JSON.stringify({ rows, keys: [...await this.ctx.storage.list()] });
    }

    /** Resets the object, so the next call admits its store again. */
    testReset() { this.ctx.abort("e2e tree reset"); }

    /** Holds or releases the facts lines deliver, so the tree projects a line's head late. */
    holdFacts(held) { this.#factsHeld = held; }

    async deliverFacts(stream, batch, ack) {
        while (this.#factsHeld) await sleep(20);
        return super.deliverFacts(stream, batch, ack);
    }
}

export class Line extends WorkerLine {
    constructor(ctx, env) {
        super(ctx, env);
        lineNames.add(ctx.id.name);
    }

    #holdsNext = false;
    #held;

    /** Holds the answer of the next queue read until `sendQueueRead`. */
    holdQueueRead() {
        this.#holdsNext = true;
        this.#held = { made: Promise.withResolvers(), sent: Promise.withResolvers() };
    }

    async queueReadMade() { await this.#held.made.promise; }

    sendQueueRead() { this.#held.sent.resolve(); }

    async queue() {
        const held = this.#holdsNext ? this.#held : undefined;
        this.#holdsNext = false;
        const read = await super.queue();
        held?.made.resolve();
        await held?.sent.promise;
        return read;
    }

    stored() { return stored(this.ctx); }

    /** Leaves an epoch-41 table in this line's store; true once it holds one. */
    async testPlantEpoch41() {
        this.ctx.storage.sql.exec("CREATE TABLE runtime_writer(x)");
        await this.ctx.storage.sync();
        return this.ctx.storage.sql.exec("SELECT count(*) AS count FROM sqlite_schema WHERE name='runtime_writer'")
            .one().count === 1;
    }

    /** Sets the store revision the next admission reads. */
    testPlantRevision(revision) { return plantRevision(this.ctx, revision); }

    /** Resets the object, so the next call admits its store again. */
    testReset() { this.ctx.abort("e2e line reset"); }

    /**
     * Makes a backed-off configure and the drive due now and runs the
     * alarm, as the line would once its backoff elapsed. Returns the
     * configure attempts recorded so far.
     */
    async testRetryNow() {
        const sql = this.ctx.storage.sql;
        const attempts = () => [...sql.exec("SELECT attempts FROM line_configure_retry")][0]?.attempts ?? 0;
        const before = attempts();
        sql.exec("UPDATE line_configure_retry SET not_before = 0");
        sql.exec("UPDATE object_protocol_timer SET deadline = 0 WHERE kind = 'line_drive'");
        await this.alarm();
        for (const end = Date.now() + 10_000; attempts() === before && Date.now() < end;) {
            await new Promise(resolve => setTimeout(resolve, 50));
        }
        return attempts();
    }
}

const owner = () => ({ principal: "e2e-owner", exp: Math.floor(Date.now() / 1000) + 600 });
const browser = () => ({ principal: "e2e@example.invalid", exp: Math.floor(Date.now() / 1000) + 600 });
const pin = { machine: "e2e-machine", runner_key: "runner-public", host_key: "host-public" };

const template = (description, spawns) => ({
    account: "openai", model: "gpt-5.6-luna", effort: "low", composition: "direct", protocol: "auto",
    description, max_tier: "mutate", tools: [], spawns, may_adopt: false, delegation: "explicit",
    requires_native_mint: false, show_model: false,
});

export const SETTINGS = {
    // The default profile is the named `main`.
    revision: 1, default_profile: { root: "coder", working_set: ["helper"] },
    profiles: { main: { root: "coder", working_set: ["helper"], display_name: "Main" } },
    templates: { coder: template("Root coder", ["helper"]), helper: template("Answers one question", []) },
    prompts: { variant: "parity" }, principals: [browser().principal], subagents: true, max_model_rounds: 16,
    compaction_enabled: false,
    tools: { web_search_max_uses: 1, web_search_allowed_domains: [], web_search_blocked_domains: [],
        x_search_allowed_handles: [] },
};

function check(condition, message, detail) {
    if (!condition) throw new Error(message + (detail === undefined ? "" : ": " + JSON.stringify(detail)));
}

async function openSocket(home) {
    const { kind, ticket } = await home.openWire(browser());
    check(kind === "upgrade", "Home issued a wire ticket", kind);
    const upgrade = await home.fetch("https://home.invalid/wire/" + ticket, { headers: { upgrade: "websocket" } });
    check(upgrade.status === 101 && upgrade.webSocket, "Home upgraded the socket");
    const socket = upgrade.webSocket;
    socket.accept();
    return socket;
}

export function wireClient(socket) {
    const frames = [];
    const all = [];
    let wake;
    socket.addEventListener("message", event => {
        const frame = event.data === "pong" ? "pong" : JSON.parse(event.data);
        frames.push(frame);
        all.push(frame);
        wake?.();
    });
    socket.addEventListener("close", () => wake?.());
    return {
        socket, frames, all,
        req(id, op) { socket.send(JSON.stringify({ frame: "request", id, op })); },
        hello(caps = []) { socket.send(JSON.stringify({ frame: "hello", proto: 14, binary_id: "e2e", caps })); },
        async read(predicate, what, timeout = 30_000) {
            const end = Date.now() + timeout;
            for (;;) {
                const at = frames.findIndex(predicate);
                if (at >= 0) return frames.splice(at, 1)[0];
                check(socket.readyState === WebSocket.OPEN && Date.now() < end, "timed out waiting for " + what,
                    all.slice(-6).map(frame => JSON.stringify(frame).slice(0, 400)));
                await new Promise(resolve => {
                    const handle = setTimeout(resolve, Math.min(500, end - Date.now()));
                    wake = () => { clearTimeout(handle); resolve(); };
                });
                wake = null;
            }
        },
    };
}

const hasText = text => frame => frame.frame === "snapshot"
    && (frame.items ?? []).some(item => item.row?.text?.includes(text));

async function holdChildren(env, held) {
    return (await env.GATEWAY.fetch("http://gateway.invalid/fixture-hold", {
        method: "POST", headers: { "plak-gateway-key": "offline-e2e-gateway" }, body: JSON.stringify({ held }),
    })).json();
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
// Rows a snapshot or a patch carries.
const rowsOf = frame => frame.frame === "snapshot" ? frame.items ?? []
    : frame.observation?.kind === "transcript_patch" ? frame.observation.body.upserts : [];
const scopeOf = frame => frame.frame === "snapshot" ? frame.scope : frame.observation?.body?.scope;

// What a client shows of agent `id`: its saved rows, from pages and the
// patches that continue them, and what it does now, from trees and the changes
// between them.
function agentScreen(client, id) {
    const rows = new Map();
    let revision;
    let patches = 0;
    let doing;
    for (const frame of client.all) {
        const { kind, body } = frame.observation ?? {};
        if (kind === "topology_navigator_snapshot") {
            doing = body.nodes.find(node => node.agent_id === id)?.live_progress?.activity;
        } else if (kind === "agent_activity") {
            for (const change of body) if (change.agent === id) doing = change.progress?.activity;
        }
        if (scopeOf(frame)?.agent !== id) continue;
        if (frame.frame === "snapshot") {
            check(Number.isSafeInteger(frame.revision?.revision), "an agent's page names its revision", frame);
            if (frame.part === 0) rows.clear();
            revision = frame.revision.revision;
        } else if (kind === "transcript_patch") {
            check(body.from_revision === revision, "an agent's patch continues what was shown", { revision, body });
            revision = body.to_revision;
            patches++;
            for (const key of body.deletes) rows.delete(JSON.stringify(key));
        }
        for (const { key, row } of rowsOf(frame)) rows.set(JSON.stringify(key), row);
    }
    return { rows: JSON.stringify([...rows].sort(([a], [b]) => a < b ? -1 : 1)), patches, doing };
}

async function counts(env) {
    return (await env.GATEWAY.fetch("http://gateway.invalid/fixture-counts", {
        headers: { "plak-gateway-key": "offline-e2e-gateway" },
    })).json();
}

// Home's read-only gateway status: allowlist, the non-secret projection and
// the degraded answers when the gateway is missing, unreachable or refuses.
async function gatewayStatus(env, home) {
    check((await home.gatewayStatus({ principal: "stranger@example.invalid", exp: browser().exp })).kind
        === "refused", "gateway status needs the Home allowlist");
    const reply = await home.gatewayStatus(browser());
    const text = await reply.text();
    const status = JSON.parse(text);
    check(reply.status === 200 && status.gateway === "reachable" && Number.isSafeInteger(status.latency_ms)
        && status.versions.includes(3) && Number.isSafeInteger(status.checked_at), "gateway reachable", status);
    check(JSON.stringify(status.accounts) === JSON.stringify([
        { account: "openai", provider: "openai", credential: "api_key", status: "ready", consent: null, ready: true,
            email: null, plan: null },
        { account: "claude/work", provider: "claude", credential: "subscription", status: "ready",
            consent: "required", ready: false, email: "owner@example.invalid", plan: "max" },
    ]), "account readiness projection", status.accounts);
    for (const secret of ["offline-e2e-gateway", "plak-gateway-key", "fixture-not-a-token", "account_binding",
        "credential_authority", "wire_identity", "fingerprint", "env_var", "environment", "fixture.profile", "11".repeat(8), "22".repeat(8), "33".repeat(8), "44".repeat(8), "55".repeat(8),
        "66".repeat(8), "77".repeat(8), "88".repeat(8), "instance", "Not An Account"]) {
        check(!text.includes(secret), "gateway status leaks nothing: " + secret);
    }
    check((await counts(env)).statusReads === 1, "one read-only status call");

    const key = "fixture-status-key";
    const fake = respond => ({ fetch: async request => {
        check(request.headers.get("plak-gateway-key") === key && request.redirect === "manual", "keyed request");
        return respond(new URL(request.url).pathname);
    } });
    const sent = [];
    const counted = { fetch: request => { sent.push(request.url); return Response.json({}); } };
    for (const [binding, secret] of [[undefined, key], [counted, ""], [counted, undefined], [{}, key]]) {
        const { ok, body } = await readGatewayStatus(binding, secret);
        check(!ok && JSON.stringify(body) === '{"gateway":"unconfigured"}', "fails closed unconfigured", body);
    }
    check(sent.length === 0, "an unconfigured status sends nothing");
    const down = await readGatewayStatus(fake(() => { throw new Error("connect ECONNREFUSED 10.0.0.1"); }), key);
    check(!down.ok && JSON.stringify(down.body) === '{"gateway":"unreachable"}', "unreachable gateway", down);
    const refused = await readGatewayStatus(fake(() => Response.json(
        { gateway_error: { code: "unauthenticated" }, detail: key }, { status: 401 })), key);
    check(!refused.ok && refused.body.gateway === "refused" && refused.body.error === "unauthenticated"
        && !JSON.stringify(refused.body).includes(key), "refused key", refused);
    const old = await readGatewayStatus(fake(() => Response.json({ versions: [2] })), key);
    check(!old.ok && old.body.gateway === "incompatible", "gateway without v3", old);
    const scoped = await readGatewayStatus(fake(path => path === "/versions" ? Response.json({ versions: [2, 3] })
        : Response.json({ gateway_error: { code: "scope_denied" } }, { status: 403 })), key);
    check(scoped.ok && scoped.body.accounts === null && scoped.body.accounts_error === "scope_denied",
        "reachable gateway that refuses the status read", scoped);
    const huge = await readGatewayStatus(fake(path => path === "/versions" ? Response.json({ versions: [3] })
        : new Response("x".repeat(70 * 1024), { status: 200 })), key);
    check(huge.ok && huge.body.accounts === null && huge.body.accounts_error === "invalid_reply",
        "oversized status reply", huge);
    const allowanceBinding = { fetch: async request => {
        const path = new URL(request.url).pathname;
        if (path === "/versions") return Response.json({ versions: [3] });
        const body = await request.json();
        if (body.request === "status") {
            return Response.json({
                response: "status",
                rows: [
                    { facts: { account: "claude", credential: { status: "ready" }, profile: null, key: null } },
                    { facts: { account: "openrouter", credential: { status: "ready" },
                        key: { fingerprint: "sha256:secret", env_var: "SECRET_ENV_NAME" } } },
                    { facts: { account: "codex/alt", credential: { status: "ready" }, profile: null, key: null,
                        identity: { account_binding: "secret-binding-codex", credential_authority: "secret-authority",
                            email: "  alt@example.com\n", plan: "P".repeat(65) },
                        wire_identity: { codex_account: "secret-wire" } } },
                    { facts: { account: "grok", credential: { status: "ready" }, profile: null, key: null,
                        identity: { email: "grok\u0007@example.com", plan: "  SuperGrok  " } } },
                ],
            });
        }
        if (body.request === "allowance" && body.account === "claude") {
            return Response.json({
                response: "allowance",
                account: "claude",
                observed_at_unix_ms: 1796667000000,
                view: {
                    account_email: " work-email@example.com ",
                    plan_label: "Claude Max",
                    repair: { url: "https://claude.ai/secret-repair" },
                    state: { ready: { meters: [{ label: "5-hour limit", reading: { percent: { floored_percent: 25, exact_percent: "25%", percent_left: 75 } }, resets_at: "2026-12-08T00:00:00Z" }] } },
                    balances: [{ label: "Extra usage", value: "$1.25 / $50.00" }],
                },
            });
        }
        if (body.request === "allowance" && (body.account === "codex/alt" || body.account === "grok")) {
            return Response.json({
                response: "allowance", account: body.account, observed_at_unix_ms: 1796667000000,
                view: { account_email: "bad\u001f@example.com", plan_label: "Pro", state: { ready: { meters: [] } },
                    balances: [] },
            });
        }
        if (body.request === "allowance" && body.account === "openrouter") {
            return Response.json({
                response: "allowance",
                account: "openrouter",
                observed_at_unix_ms: 1796667000000,
                view: { limit: 50, limit_remaining: 42.5, limit_reset: "monthly", usage: 7.5, usage_daily: 0.5, usage_weekly: 2.0, usage_monthly: 7.5, is_free_tier: false },
            });
        }
        return Response.json({ response: "refused", refusal: { reason: "unknown" } }, { status: 400 });
    } };
    const withAllowance = await readGatewayStatus(allowanceBinding, key);
    const serialized = JSON.stringify(withAllowance.body);
    const [claude, openrouter, codexAlt, grok] = withAllowance.body.accounts ?? [];
    check(withAllowance.ok && withAllowance.body.accounts.length === 4
        && claude.email === "work-email@example.com" && claude.plan === "Claude Max"
        && claude.allowance?.meters?.[0]?.percent_left === 75
        && openrouter.email === null && openrouter.plan === null && openrouter.allowance?.remaining_usd === 42.5
        && codexAlt.email === "alt@example.com" && codexAlt.plan === "Pro"
        && grok.email === null && grok.plan === "SuperGrok",
    "email and plan come from identity, else the allowance view, trimmed and bounded", withAllowance.body);
    for (const leaked of ["account_email", "plan_label", "repair", "secret-repair", "secret-binding", "secret-authority",
        "secret-wire", "account_binding", "credential_authority", "wire_identity", "fingerprint", "sha256:secret",
        "env_var", "SECRET_ENV_NAME", "\\u0007", "\\u001f", "bad", "PPPP"]) {
        check(!serialized.includes(leaked), "allowance status leaks nothing: " + leaked, withAllowance.body);
    }
    // Explicit refreshDue: fenced POST /v3/facts + POST /v3/refresh (if_due)
    // renews expired subscription tokens and reloads live limits; default GET never refreshes.
    const seenRefreshCalls = [];
    const renewed = new Set();
    const busyOnce = new Set(["claude"]);
    const refreshBinding = { fetch: async request => {
        const path = new URL(request.url).pathname;
        if (path === "/versions") return Response.json({ versions: [3] });
        const body = await request.json();
        if (path === "/v3/admin" && body.request === "status") {
            return Response.json({
                response: "status",
                rows: [
                    { facts: { account: "claude", credential: { status: "ready" }, profile: null, key: null } },
                    { facts: { account: "grok", credential: { status: renewed.has("grok") ? "ready" : "refresh_required" }, profile: null, key: null } },
                ],
            });
        }
        if (path === "/v3/facts") {
            const acct = body.accounts[0];
            seenRefreshCalls.push(["facts", acct]);
            return Response.json({
                facts: [{
                    account: acct,
                    credential: { status: acct === "grok" ? "refresh_required" : "ready", generation: acct === "claude" ? 7 : 3 },
                    identity: { account_binding: "secret-binding-" + acct },
                    profile: null,
                    key: null,
                }],
            });
        }
        if (path === "/v3/refresh") {
            seenRefreshCalls.push(["refresh", body.account, body.mode?.mode, body.mode?.expected?.generation]);
            check(body.mode?.mode === "if_due"
                && body.mode?.expected?.account_binding === "secret-binding-" + body.account,
            "refresh uses exact fenced if_due mode", body);
            renewed.add(body.account);
            return Response.json({
                facts: {
                    account: body.account,
                    credential: { status: "ready", generation: body.mode.expected.generation + 1 },
                    identity: { account_binding: "secret-binding-" + body.account, credential_authority: "secret-authority",
                        email: body.account + "@example.com", plan: body.account === "grok" ? "SuperGrok" : null },
                    profile: null,
                    key: null,
                },
            });
        }
        if (path === "/v3/admin" && body.request === "allowance") {
            if (!renewed.has(body.account)) {
                return Response.json({
                    response: "allowance", account: body.account,
                    observed_at_unix_ms: 1796667000000, view: null, unavailable: "refresh-required",
                });
            }
            if (busyOnce.delete(body.account)) {
                return Response.json({
                    response: "allowance", account: body.account,
                    observed_at_unix_ms: 1796667002000, view: null, unavailable: "busy",
                });
            }
            return Response.json({
                response: "allowance", account: body.account,
                observed_at_unix_ms: 1796667005000,
                view: {
                    state: { ready: { meters: [{ label: body.account === "claude" ? "5-hour limit" : "Monthly limit", reading: { percent: { floored_percent: 12, exact_percent: "12%", percent_left: 88 } } }] } },
                    balances: [],
                },
            });
        }
        return Response.json({ response: "refused", refusal: { reason: "unknown" } }, { status: 400 });
    } };
    const readOnly = await readGatewayStatus(refreshBinding, key);
    check(readOnly.ok && seenRefreshCalls.length === 0
        && readOnly.body.accounts[0].allowance?.unavailable === "refresh-required"
        && readOnly.body.accounts[1].status === "refresh_required" && !readOnly.body.accounts[1].allowance,
    "read-only GET never triggers token refresh", { readOnly, seenRefreshCalls });
    const afterRefresh = await readGatewayStatus(refreshBinding, key, Date.now, { refreshDue: true });
    const afterJson = JSON.stringify(afterRefresh.body);
    check(afterRefresh.ok
        && !afterJson.includes("secret-binding") && !afterJson.includes("secret-authority")
        && !afterJson.includes("account_binding") && !afterJson.includes("credential_authority")
        && afterRefresh.body.accounts[0].email === "claude@example.com" && afterRefresh.body.accounts[0].plan === null
        && afterRefresh.body.accounts[1].email === "grok@example.com"
        && afterRefresh.body.accounts[1].plan === "SuperGrok"
        && afterRefresh.body.accounts[0].allowance?.meters?.[0]?.percent_left === 88
        && afterRefresh.body.accounts[1].ready === true
        && afterRefresh.body.accounts[1].allowance?.meters?.[0]?.percent_left === 88
        && seenRefreshCalls.some(c => c[0] === "refresh" && c[1] === "claude" && c[2] === "if_due" && c[3] === 7)
        && seenRefreshCalls.some(c => c[0] === "refresh" && c[1] === "grok" && c[2] === "if_due" && c[3] === 3),
    "explicit refreshDue renews both refresh-required allowance and refresh_required status, keeping email and plan"
        + " without leaking identity digests",
    { afterRefresh, seenRefreshCalls });
    check((await home.refreshGatewayStatus({ principal: "stranger@example.invalid", exp: browser().exp })).kind
        === "refused", "refreshGatewayStatus needs the Home allowlist");
    check((await home.refreshGatewayStatus(browser())).status === 200, "refreshGatewayStatus succeeds for allowlisted browser");
    console.log("e2e: gateway status " + JSON.stringify(status));
}

const LEAKS = ["offline-e2e-gateway", "plak-gateway-key", "fixture-not-a-token", "account_binding",
    "credential_authority", "wire_identity", "fingerprint", "env_var", "repair", "account_email", "plan_label",
    "secret-", "generation", "fixture.profile", "instance"];

// The fast account list and the per-account read: one account's slow provider
// or token refresh never delays another's row, and each reply is the same
// non-secret projection as the status read.
async function gatewayAccounts(env, home) {
    const stranger = { principal: "stranger@example.invalid", exp: browser().exp };
    check((await home.gatewayAccounts(stranger)).kind === "refused", "the account list needs the Home allowlist");
    check((await home.gatewayAccount(stranger, "openai")).kind === "refused", "an account needs the Home allowlist");
    check((await home.gatewayAccount(stranger, "openai", true)).kind === "refused",
        "an account refresh needs the Home allowlist");
    const before = await counts(env);
    const list = await home.gatewayAccounts(browser());
    const listText = await list.text();
    const listed = JSON.parse(listText);
    check(list.status === 200 && listed.gateway === "reachable" && Number.isSafeInteger(listed.latency_ms)
        && listed.versions.includes(3) && Number.isSafeInteger(listed.checked_at), "account list reachable", listed);
    check(JSON.stringify(listed.accounts) === JSON.stringify([
        { account: "openai", provider: "openai", credential: "api_key", status: "ready", consent: null, ready: true,
            email: null, plan: null },
        { account: "claude/work", provider: "claude", credential: "subscription", status: "ready",
            consent: "required", ready: false, email: "owner@example.invalid", plan: "max" },
    ]), "the account list is the status projection", listed.accounts);
    const one = await home.gatewayAccount(browser(), "claude/work");
    const oneText = await one.text();
    const single = JSON.parse(oneText);
    check(one.status === 200 && JSON.stringify(Object.keys(single)) === '["account","checked_at"]'
        && Number.isSafeInteger(single.checked_at)
        && JSON.stringify(single.account) === JSON.stringify(listed.accounts[1]), "one account's row", single);
    const refreshed = await home.gatewayAccount(browser(), "openai", true);
    check(refreshed.status === 200 && JSON.stringify((await refreshed.json()).account)
        === JSON.stringify(listed.accounts[0]), "an API-key account's refresh is its plain row");
    for (const secret of LEAKS) {
        check(!listText.includes(secret) && !oneText.includes(secret), "account reads leak nothing: " + secret);
    }
    const missing = await home.gatewayAccount(browser(), "grok");
    const missingBody = await missing.json();
    check(missing.status === 404 && missingBody.error === "unknown_account"
        && Number.isSafeInteger(missingBody.checked_at) && Object.keys(missingBody).length === 2,
    "an account the gateway does not custody", missingBody);
    const after = await counts(env);
    check(after.statusReads === before.statusReads + 1
        && JSON.stringify(after.accountReads) === JSON.stringify(["claude/work", "openai", "grok"])
        && after.facts === before.facts, "one list read and one status read per named account", after);
    for (const invalid of ["Not An Account", "claude/", "", "claude/work/x", undefined, 7, null]) {
        const refused = await home.gatewayAccount(browser(), invalid, true);
        check(refused.status === 404 && (await refused.json()).error === "unknown_account",
            "a name outside the account grammar", invalid);
    }
    check(JSON.stringify((await counts(env)).accountReads) === JSON.stringify(after.accountReads),
        "a name outside the grammar sends nothing");

    const key = "fixture-account-key";
    const sent = [];
    const counted = { fetch: request => { sent.push(request.url); return Response.json({}); } };
    for (const [binding, secret] of [[undefined, key], [counted, ""], [counted, undefined], [{}, key]]) {
        const list = await readGatewayAccounts(binding, secret);
        check(!list.ok && JSON.stringify(list.body) === '{"gateway":"unconfigured"}', "list fails closed", list);
        const one = await readGatewayAccount(binding, secret, "claude", { refreshDue: true });
        check(one.status === 503 && JSON.stringify(one.body) === '{"gateway":"unconfigured"}',
            "account fails closed", one);
    }
    check(sent.length === 0, "an unconfigured account read sends nothing");
    const fake = respond => ({ fetch: async request => {
        check(request.headers.get("plak-gateway-key") === key && request.redirect === "manual", "keyed request");
        return respond(new URL(request.url).pathname);
    } });
    const down = await readGatewayAccount(fake(() => { throw new Error("connect ECONNREFUSED 10.0.0.1"); }), key, "claude");
    check(down.status === 503 && JSON.stringify(down.body) === '{"gateway":"unreachable"}', "unreachable account", down);
    const refusedKey = await readGatewayAccount(fake(() => Response.json(
        { gateway_error: { code: "unauthenticated" }, detail: key }, { status: 401 })), key, "claude");
    check(refusedKey.status === 503
        && JSON.stringify(refusedKey.body) === '{"gateway":"reachable","error":"unauthenticated"}',
    "a refused account read keeps only the code", refusedKey);
    const scoped = await readGatewayAccount(fake(() => Response.json(
        { gateway_error: { code: "scope_denied" } }, { status: 403 })), key, "claude");
    check(scoped.status === 404 && JSON.stringify(scoped.body) === '{"error":"unknown_account"}',
        "an account outside the key's scopes is unknown to it", scoped);
    const garbled = await readGatewayAccount(fake(() => new Response("x".repeat(70 * 1024))), key, "claude");
    check(garbled.status === 503 && garbled.body.error === "invalid_reply", "oversized account reply", garbled);
    const other = await readGatewayAccount(fake(() => Response.json({ response: "status", rows: [
        { facts: { account: "codex", credential: { status: "ready" }, profile: null, key: null } }] })), key, "claude");
    check(other.status === 404, "another account's row is never shown for this one", other);

    // Three subscription accounts: `claude` is ready, `grok` needs its token
    // renewed, and `codex`'s provider never answers. Every call is recorded.
    const provider = () => {
        const calls = [];
        const renewed = new Set();
        const facts = account => ({
            account, profile: null, key: null,
            credential: { status: account === "grok" && !renewed.has(account) ? "refresh_required" : "ready",
                generation: renewed.has(account) ? 4 : 3 },
            identity: { account_binding: "secret-binding-" + account, credential_authority: "secret-authority",
                email: account + "@example.com", plan: "Plan " + account },
            wire_identity: { device: "secret-wire" },
        });
        const fetch = async request => {
            const path = new URL(request.url).pathname;
            if (path === "/versions") {
                calls.push(["versions"]);
                return Response.json({ versions: [3] });
            }
            const body = await request.json();
            if (path === "/v3/admin" && body.request === "status") {
                calls.push(["status", ...body.accounts]);
                const names = body.accounts.length ? body.accounts : ["claude", "grok", "codex"];
                return Response.json({ response: "status", rows: names.map(account => ({ facts: facts(account) })) });
            }
            if (path === "/v3/admin" && body.request === "allowance") {
                calls.push(["allowance", body.account]);
                if (body.account === "codex") {
                    await new Promise((_, reject) => request.signal.addEventListener("abort",
                        () => reject(new Error("aborted"))));
                }
                return Response.json({
                    response: "allowance", account: body.account, observed_at_unix_ms: 1796667005000,
                    view: { account_email: "view@example.com", plan_label: "View plan",
                        repair: { url: "https://provider.invalid/secret-repair" },
                        state: { ready: { meters: [{ label: "5-hour limit",
                            reading: { percent: { floored_percent: 12, exact_percent: "12%", percent_left: 88 } } }] } },
                        balances: [] },
                });
            }
            if (path === "/v3/facts") {
                calls.push(["facts", ...body.accounts]);
                return Response.json({ facts: body.accounts.map(facts) });
            }
            if (path === "/v3/refresh") {
                calls.push(["refresh", body.account, body.mode?.mode, body.mode?.expected?.account_binding,
                    body.mode?.expected?.generation]);
                renewed.add(body.account);
                return Response.json({ facts: facts(body.account) });
            }
            return Response.json({ response: "refused", refusal: { reason: "unknown" } }, { status: 400 });
        };
        return { calls, binding: { fetch } };
    };
    const projected = (account, status, ready) => ({ account, provider: account, credential: "subscription", status,
        consent: null, ready, email: account + "@example.com", plan: "Plan " + account });
    const meters = { kind: "meters", observed_at: 1796667005000, meters: [{ label: "5-hour limit", group: null,
        percent_used: 12, percent_left: 88, exact_percent: "12%", amounts: null, resets_at: null }], balances: [],
        unavailable: null };

    // The list answers from `/versions` and one status read, with no
    // allowance call, although `codex`'s allowance would never return.
    const fast = provider();
    const quick = await readGatewayAccounts(fast.binding, key);
    check(quick.ok && JSON.stringify(quick.body.accounts) === JSON.stringify([projected("claude", "ready", true),
        projected("grok", "refresh_required", false), projected("codex", "ready", true)])
        && JSON.stringify(fast.calls) === '[["versions"],["status"]]',
    "the fast list reads no allowance and refreshes nothing", { quick, calls: fast.calls });

    // `claude`'s row and limits arrive while `codex`'s provider still hangs.
    const slow = provider();
    const hung = readGatewayAccount(slow.binding, key, "codex");
    const ready = await readGatewayAccount(slow.binding, key, "claude");
    check(ready.status === 200 && JSON.stringify(ready.body) === JSON.stringify(
        { account: { ...projected("claude", "ready", true), allowance: meters } }),
    "one ready account with its live allowance", ready);
    check(JSON.stringify(slow.calls.map(call => call.join(" ")).sort()) === JSON.stringify(
        ["allowance claude", "allowance codex", "status claude", "status codex"]),
    "a slow provider never blocks another account's read", slow.calls);

    // A plain read never refreshes; `refreshDue` renews only the named account.
    const due = await readGatewayAccount(slow.binding, key, "grok");
    check(due.status === 200 && JSON.stringify(due.body) === JSON.stringify(
        { account: projected("grok", "refresh_required", false) }) && slow.calls.length === 5
        && JSON.stringify(slow.calls.at(-1)) === '["status","grok"]', "a GET never renews a due token", due);
    const renewal = await readGatewayAccount(slow.binding, key, "grok", { refreshDue: true });
    check(renewal.status === 200 && JSON.stringify(renewal.body) === JSON.stringify(
        { account: { ...projected("grok", "ready", true), allowance: meters } }),
    "an explicit refresh renews the due token and reads its limits", renewal);
    check(JSON.stringify(slow.calls.slice(5)) === JSON.stringify([["status", "grok"], ["facts", "grok"],
        ["refresh", "grok", "if_due", "secret-binding-grok", 3], ["allowance", "grok"]]),
    "the refresh is fenced, if_due, and touches only the named account", slow.calls);
    const again = await readGatewayAccount(slow.binding, key, "claude", { refreshDue: true });
    check(again.status === 200 && again.body.account.allowance.meters[0].percent_left === 88
        && !slow.calls.slice(9).some(call => call[0] === "refresh" || call[0] === "facts"),
    "a ready account's refresh renews nothing", slow.calls);
    const text = JSON.stringify([quick.body, ready.body, due.body, renewal.body, again.body]);
    for (const secret of LEAKS) check(!text.includes(secret), "account projections leak nothing: " + secret, text);
    // The hung allowance read ends at its own bound as an unavailable meter.
    const late = await hung;
    check(late.status === 200 && late.body.account.account === "codex" && late.body.account.ready === true
        && JSON.stringify(late.body.account.allowance) === '{"kind":"meters","observed_at":null,"unavailable":"unreachable"}',
    "a hung provider degrades only its own account", late);
    console.log("e2e: gateway accounts " + JSON.stringify(single));
}

// Browser settings: the allowlist reads and writes the document under CAS,
// but only the owner's admin route may change `principals`.
async function browserSettings(home) {
    const stranger = { principal: "stranger@example.invalid", exp: browser().exp };
    check((await home.browserSettings(stranger)).kind === "refused", "settings read needs the Home allowlist");
    check((await home.browserSettings({ ...browser(), exp: 0 })).kind === "refused", "expired browser refused");
    const read = await home.browserSettings(browser());
    const current = await read.json();
    check(read.status === 200 && read.headers.get("etag") === '"1"' && current.revision === "1"
        && JSON.stringify(current.document.principals) === JSON.stringify(SETTINGS.principals)
        && current.document.templates.coder.model === SETTINGS.templates.coder.model, "settings read", current);
    const metadata = ["display_name", "summary", "tags"];
    check([current.document.default_profile, ...Object.values(current.document.templates)]
        .every(part => metadata.every(key => !(key in part))), "a document without human metadata gains none", current);
    const coder = fields => ({ ...SETTINGS, templates: { ...SETTINGS.templates,
        coder: { ...SETTINGS.templates.coder, ...fields } } });
    const push = (revision, document, identity = browser()) => home.putBrowserSettings(identity, revision,
        new Response(typeof document === "string" ? document : JSON.stringify(document)).body);
    const { principals: _, ...withoutPrincipals } = SETTINGS;
    for (const [label, revision, document, code] of [
        ["cannot widen the allowlist", "1", { ...SETTINGS, principals: [...SETTINGS.principals, "intruder@example.invalid"] }, 400],
        ["cannot replace the allowlist", "1", { ...SETTINGS, principals: ["intruder@example.invalid"] }, 400],
        ["cannot lock itself out", "1", { ...SETTINGS, principals: [] }, 400],
        ["principals are required", "1", withoutPrincipals, 400],
        ["principals must be a list", "1", { ...SETTINGS, principals: SETTINGS.principals[0] }, 400],
        ["not JSON", "1", "{", 400],
        ["invalid HostedSettings", "1", { ...SETTINGS, max_model_rounds: "many" }, 400],
        ["unknown settings field", "1", { ...SETTINGS, runner_pins: {} }, 400],
        ["overlong display name", "1", coder({ display_name: "n".repeat(65) }), 400],
        ["control character in a summary", "1", coder({ summary: "line\nbreak" }), 400],
        ["overlong tag", "1", coder({ tags: ["t".repeat(33)] }), 400],
        ["too many profile tags", "1", { ...SETTINGS,
            default_profile: { ...SETTINGS.default_profile, tags: Array(9).fill("t") } }, 400],
        ["oversized settings", "1", "x".repeat(1_000_001), 400],
        ["stale CAS", "0", SETTINGS, 412],
        ["future CAS", "2", SETTINGS, 412],
        ["stale CAS with changed principals", "0", { ...SETTINGS, principals: [] }, 412],
        ["stale CAS with malformed principal", "0", { ...SETTINGS, principals: [1] }, 412],
        ["duplicate principal", "1", { ...SETTINGS, principals: [...SETTINGS.principals, ...SETTINGS.principals] }, 400],
        ["overflow CAS", "18446744073709551616", SETTINGS, 428],
        ["malformed CAS", "01", SETTINGS, 428],
    ]) {
        const reply = await push(revision, document);
        check(reply.status === code, label, reply.status ?? reply);
    }
    check((await push("1", SETTINGS, stranger)).kind === "refused", "settings write needs the Home allowlist");
    check((await (await home.browserSettings(browser())).json()).revision === "1", "refused writes changed nothing");
    const human = { display_name: "Hélper", summary: "s".repeat(200), tags: Array(8).fill("t".repeat(32)) };
    const edited = { ...SETTINGS, default_profile: { ...SETTINGS.default_profile, display_name: "Default" },
        templates: { ...SETTINGS.templates,
            helper: { ...SETTINGS.templates.helper, description: "Answers one question well", ...human } } };
    const saved = await push("1", edited);
    const body = await saved.json();
    check(saved.status === 200 && saved.headers.get("etag") === '"2"' && body.revision === "2"
        && body.document.templates.helper.description === "Answers one question well"
        && JSON.stringify(body.document.principals) === JSON.stringify(SETTINGS.principals), "settings saved", body);
    check(metadata.every(key => JSON.stringify(body.document.templates.helper[key]) === JSON.stringify(human[key]))
        && body.document.default_profile.display_name === "Default" && !("tags" in body.document.default_profile)
        && metadata.every(key => !(key in body.document.templates.coder)),
    "human metadata is stored at its bounds and absent where unset", body.document);
    const admin = await home.admin(owner(), { kind: "getSettings" }, null);
    check(admin.headers.get("etag") === '"2"' && (await admin.json()).templates.helper.description
        === "Answers one question well", "the owner sees the browser's revision");
    check((await push("1", SETTINGS)).status === 412, "the replaced revision is stale");

    // `line_tools` names deployment secrets and the servers they are sent
    // to, so only the owner sets it; the browser must echo it unchanged.
    const adminPut = (revision, document) => home.admin(owner(), { kind: "putSettings", expectedRevision: revision },
        new Response(JSON.stringify(document)).body);
    const lineTools = { templates: { coder: { mcp: ["docs"] } },
        mcp: { docs: { url: "https://docs.example/mcp", headers: { "X-Workspace": "ws-1" } } } };
    const server = fields => ({ ...lineTools, mcp: { docs: { ...lineTools.mcp.docs, ...fields } } });
    for (const [label, tools] of [
        ["owner cannot send a deployment secret", server({ bearer_secret: "RUNNER_EDGE_KEY" })],
        ["owner cannot name plain http", server({ url: "http://docs.example/mcp" })],
        ["owner cannot set Host", server({ headers: { Host: "attacker.example" } })],
    ]) {
        const reply = await adminPut("2", { ...edited, line_tools: tools });
        check(reply.status === 400 && (await reply.text()).startsWith("line_tools mcp server `docs`"), label);
    }
    check((await adminPut("2", { ...edited, line_tools: lineTools })).status === 204, "owner sets line_tools");
    const withTools = (await (await home.browserSettings(browser())).json()).document;
    check(JSON.stringify(withTools.line_tools.mcp.docs.url) === '"https://docs.example/mcp"', "line_tools stored",
        withTools);
    const { line_tools: _tools, ...withoutTools } = withTools;
    for (const [label, document] of [
        ["browser cannot redirect a server", { ...withTools, line_tools: server({ url: "https://attacker.example/mcp" }) }],
        ["browser cannot add a bearer secret", { ...withTools, line_tools: server({ bearer_secret: "DOCS_TOKEN" }) }],
        ["browser cannot enable a server for another template", { ...withTools,
            line_tools: { ...lineTools, templates: { ...lineTools.templates, helper: { mcp: ["docs"] } } } }],
        ["browser cannot drop line_tools", withoutTools],
    ]) {
        const reply = await push("3", document);
        check(reply.status === 400, label, reply.status ?? reply);
    }
    const kept = await push("3", { ...withTools, default_profile: { ...withTools.default_profile,
        display_name: "Kept" } });
    check(kept.status === 200 && (await kept.json()).document.line_tools.mcp.docs.url
        === "https://docs.example/mcp", "a browser edit that echoes line_tools is saved");
    check((await adminPut("4", edited)).status === 204, "owner clears line_tools");
    console.log("e2e: browser settings");
}

function hex(bytes) {
    return [...new Uint8Array(bytes)].map(byte => byte.toString(16).padStart(2, "0")).join("");
}

// Relay presence against a scripted RunnerLink namespace: the probe names the
// paired relay route and fails closed on anything but a live runner leg.
async function presence() {
    const machine = "presence-machine";
    const hashed = hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(machine)));
    const homeId = "00000000-0000-4000-8000-0000000000aa";
    const route = (h = hashed, id = homeId) => "/v1/test/" + h + "/" + id;
    const pins = [{ name: "mac", machine }];
    const probe = async (reply, { relay = "wss://relay.test" + route(), runners, env = {}, timeout } = {}) => {
        const seen = [];
        const namespace = {
            idFromName: name => "id:" + name,
            get: id => ({ fetch: async (url, init) => { seen.push({ id, url, headers: init.headers, method: init.method });
                return reply(); } }),
        };
        const result = await runnerPresence({ RUNNER_LINK: namespace, HOME_ID: homeId,
            RUNNERS: runners ?? JSON.stringify({ mac: { relay } }), ...env }, pins, timeout);
        return { result, seen };
    };
    const offline = [{ name: "mac", runner_id: machine, online: false, channels: 0, channel_cap: null, load: null }];
    const unknown = [{ name: "mac", runner_id: machine, online: null, channels: 0, channel_cap: null, load: null }];
    const same = (actual, expected, what) => check(JSON.stringify(actual) === JSON.stringify(expected), what, actual);

    const load = { jobs: 3, load1: 1.5, mem_used: 4, mem_total: 8, sampled_at: 1 };
    const live = await probe(() => Response.json({ online: true, channels: 2, cap: 128, load, checked_at: 1 }));
    same(live.result, [{ name: "mac", runner_id: machine, online: true, channels: 2, channel_cap: 128, load }],
        "a live runner is online with its channel use, cap and load");
    same((await probe(() => Response.json({ online: true, channels: 2, checked_at: 1 }))).result,
        [{ name: "mac", runner_id: machine, online: true, channels: 2, channel_cap: null, load: null }],
        "a relay that reports no cap or load leaves them unknown");
    check(live.seen.length === 1 && live.seen[0].id === "id:test/" + hashed
        && live.seen[0].url === "https://runner-link.invalid/hosted-status" && live.seen[0].method === undefined
        && JSON.stringify(live.seen[0].headers) === JSON.stringify({ "plak-link-hosted": JSON.stringify({ route: route() }) }),
        "the probe is a hosted-status GET for the paired route, with no upgrade", live.seen);
    same((await probe(() => Response.json({ online: false, channels: 0 }))).result, offline,
        "an explicitly offline runner reads as offline");
    for (const [label, reply, options] of [
        ["a refused probe", () => new Response(null, { status: 403 })],
        ["a failed probe", () => { throw new Error("fixture"); }],
        ["a malformed reply", () => new Response("{")],
        ["a non-boolean online", () => Response.json({ online: "yes", channels: 0 })],
        ["a negative channel count", () => Response.json({ online: true, channels: -1 })],
        ["a slow relay", () => new Promise(() => {}), { timeout: 50 }],
    ]) same((await probe(reply, options)).result, unknown, label + " reads as unknown");
    for (const [label, options] of [
        ["another machine's route", { relay: "wss://relay.test" + route("b".repeat(64)) }],
        ["another home's route", { relay: "wss://relay.test" + route(hashed, "00000000-0000-4000-8000-0000000000bb") }],
        ["a non-wss relay", { relay: "https://relay.test" + route() }],
        ["a longer relay path", { relay: "wss://relay.test" + route() + "/x" }],
        ["an unconfigured runner", { runners: "{}" }],
        ["malformed RUNNERS", { runners: "{" }],
    ]) {
        const { result, seen } = await probe(() => Response.json({ online: true, channels: 0 }), options);
        same(result, unknown, label + " reads as unknown");
        check(seen.length === 0, label + " is never probed");
    }
    const started = Date.now();
    await probe(() => new Promise(() => {}));
    check(Date.now() - started < 5_000, "the default probe deadline is short");
    for (const env of [{ RUNNER_LINK: undefined }, { HOME_ID: undefined }]) {
        same((await probe(() => Response.json({ online: true, channels: 0 }), { env })).result, unknown,
            "no relay binding is unknown");
    }
    console.log("e2e: runner presence");
}

// A root "tools" turn: three rounds, a tool call in each of the first two,
// the last held by the gateway after its first text chunk.
async function midTurnTools(env, client, prompt, node) {
    const tree = objectStub(env.TREE, "tree:" + node.tree_id);
    const from = client.all.length;
    // Any frame since the prompt; one frame may satisfy several waits.
    const seen = async (predicate, what, timeout = 30_000) => {
        for (const end = Date.now() + timeout; !client.all.slice(from).some(predicate); await sleep(50)) {
            check(client.socket.readyState === WebSocket.OPEN && Date.now() < end, "timed out waiting for " + what,
                client.all.slice(-4).map(frame => JSON.stringify(frame).slice(0, 600)));
        }
    };
    const root = frame => scopeOf(frame) === "root";
    const assistant = text => frame => root(frame)
        && rowsOf(frame).some(item => item.row?.kind === "assistant" && item.row.text === text);
    const settledTool = name => frame => root(frame) && rowsOf(frame).some(item =>
        item.row?.kind === "tool" && item.row.name === name && item.row.state === "succeeded");
    const ended = () => client.all.slice(from).some(frame =>
        frame.observation?.kind === "set_busy" && frame.observation.body === false);
    await holdChildren(env, "tools");
    try {
        prompt(61, "tools please");
        await client.read(frame => frame.id === 61, "tools receipt");
        await seen(assistant("Looking around."), "round one prose mid-turn");
        await seen(settledTool("list_agents"), "round one tool row mid-turn");
        await seen(assistant("Second look."), "round two prose mid-turn");
        await seen(settledTool("tool_call"), "round two tool row mid-turn");
        // The held round's first chunk streams as its own live row: a
        // seeded baseline or a stream event, never appended to round two.
        await seen(frame => (frame.frame === "snapshot" && (frame.live_rows ?? []).length > 0
            && rowsOf(frame).some(item => JSON.stringify(item.key) === JSON.stringify(frame.live_rows[0].row)
                && item.row?.text === "all"))
            || (frame.observation?.kind === "transcript_stream" && frame.observation.body.text === "all"),
        "round three live text mid-turn");
        check(!ended() && await tree.rootTurn() !== null, "the turn is still running");
        check(!client.all.slice(from).some(frame => JSON.stringify(frame).includes("all tools done")),
            "the held round has not committed");
    } finally {
        await holdChildren(env, null);
    }
    await seen(assistant("all tools done"), "held round committed", 60_000);
    await seen(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
        "tools turn idle");
    const frames = client.all.slice(from);
    const last = frames.findLast(frame => frame.frame === "snapshot" && root(frame));
    const texts = rowsOf(last).filter(item => item.row?.kind === "assistant").map(item => item.row.text);
    for (const text of ["Looking around.", "Second look.", "all tools done"]) {
        check(texts.filter(row => row === text).length === 1, "one committed row for " + text, texts);
    }
    check((last.live_rows ?? []).length === 0, "no live row survives the turn", last.live_rows);
    const tools = rowsOf(last).filter(item => item.row?.kind === "tool").map(item => item.row.name);
    check(tools.filter(name => name === "list_agents").length === 1
        && tools.filter(name => name === "tool_call").length >= 1, "one row per tool call", tools);
    for (const joined of ["Looking around.Second", "Second look.all", "Looking around.all"]) {
        check(!frames.some(frame => JSON.stringify(frame).includes(joined)), "rounds never share a live row: " + joined);
    }
    console.log("e2e: a multi-round tool turn streamed each round before it ended");
}

// A fork starts from its idle source's history and the two then diverge:
// each side's later turns never reach the other's model.
async function forkScenario(home) {
    // A fresh socket: the main flow's browser identity may have expired.
    const client = wireClient(await openSocket(home));
    client.hello();
    await client.read(frame => frame.frame === "welcome", "fork welcome");
    let id = 0;
    client.req(++id, { op: "new_session", request_id: crypto.randomUUID(),
        runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
    const created = (await client.read(frame => frame.id === id, "fork source created")).outcome.ok;
    check(created?.answer === "created", "fork source created", created);
    const attach = async node => {
        client.req(++id, { op: "attach", node });
        const attached = (await client.read(frame => frame.id === id, "attach")).outcome.ok;
        check(attached?.answer === "attached", "attached", attached);
        return attached.attachment;
    };
    const turn = async (attachment, text, answer) => {
        client.frames.splice(0, client.frames.length);
        client.req(++id, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
            intent: { kind: "prompt", body: { text, images: [] } } });
        check((await client.read(frame => frame.id === id, text)).outcome.ok?.answer === "accepted", text);
        const frame = await client.read(hasText(answer), "answer to " + text);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            text + " idle");
        return frame.items.map(item => item.row?.text ?? "").find(row => row.includes(answer));
    };
    let source = await attach(created.node);
    await turn(source, "before the fork", "echo before the fork");

    // The root's export may trail its terminal; the fork waits for it.
    const forkId = crypto.randomUUID();
    let forked;
    for (const end = Date.now() + 30_000; ; await new Promise(resolve => setTimeout(resolve, 250))) {
        client.req(++id, { op: "intent", attachment: source, client_id: forkId, blobs: [],
            intent: { kind: "fork_session", body: { account: null, compact: false } } });
        forked = (await client.read(frame => frame.id === id, "fork receipt")).outcome;
        if (forked.ok || forked.refused?.detail !== "fork waits for an idle session" || Date.now() > end) break;
    }
    check(forked.ok?.answer === "moved" && forked.ok.node.tree_id !== created.node.tree_id, "forked", forked);
    const moved = await client.read(frame => frame.frame === "moved", "moved frame");
    check(moved.attachment === source && moved.request_id === forkId
        && JSON.stringify(moved.node) === JSON.stringify(forked.ok.node), "the source attachment moved", moved);

    const fork = await attach(forked.ok.node);
    check((await turn(fork, "history in fork", "history: ")).endsWith("history: before the fork"),
        "the fork's model reads its source's turns");
    source = await attach(created.node);
    const sourceHistory = await turn(source, "history in source", "history: ");
    check(sourceHistory.endsWith("history: before the fork") && !sourceHistory.includes("in fork"),
        "the fork's turn never reached its source", sourceHistory);
    const forkAgain = await turn(await attach(forked.ok.node), "history again", "history: before the fork | history in fork");
    check(!forkAgain.includes("in source"), "the source's later turn never reached the fork", forkAgain);
    console.log("e2e: a fork kept its source's history and the two diverged");
    client.socket.close(1000);
}

export const e2e = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body);
        check(put.status === 204, "settings pushed", put.status);
        const staged = await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body);
        check(staged.status === 204, "preview runner pin staged", staged.status);

        await gatewayStatus(env, home);
        await gatewayAccounts(env, home);
        await browserSettings(home);
        await presence();
        check((await home.runnersStatus({ principal: "stranger@example.invalid", exp: browser().exp })).kind
            === "refused", "runner status needs the Home allowlist");
        const runners = await home.runnersStatus(browser());
        const runnersBody = await runners.json();
        check(runners.status === 200 && Number.isSafeInteger(runnersBody.checked_at)
            && JSON.stringify(runnersBody.runners) === JSON.stringify(
                [{ name: "remote", runner_id: pin.machine, online: null, channels: 0, channel_cap: null, load: null, roots: null }]),
        "runner status without a relay binding is unknown", runnersBody);
        // Without a relay binding or a deployment route the listing degrades and sends nothing.
        const noRelay = await home.runnerDirectories(browser(), "remote", new Response("{}").body);
        check(noRelay.status === 200 && JSON.stringify(await noRelay.json()) === JSON.stringify(
            { runner: "remote", roots: [], entries: [], truncated: false, unavailable: true }),
        "a directory listing without a runner route is unavailable");
        check((await home.runnerDirectories(browser(), "absent", new Response("{}").body)).status === 404,
            "a directory listing names a paired runner");

        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(100, { op: "session_options" });
        const options = (await client.read(frame => frame.id === 100, "session options")).outcome.ok?.options;
        check(options?.runners?.length === 1 && options.runners[0].runner.runner_id === pin.machine
            && options.runners[0].status.status === "ready", "without a relay a paired runner stays ready", options);
        // The gateway's accounts by kind, and a row per template, ready when
        // its kind's default account is.
        check(JSON.stringify(options.accounts) === JSON.stringify([
            { kind: "claude", rows: [{ account: "claude/work", ready: false }] },
            { kind: "openai", rows: [{ account: "openai", ready: true }] },
        ]), "session options list the gateway's accounts by kind", options.accounts);
        check(JSON.stringify(options.templates.map(row => [row.name, row.account, row.readiness])) === JSON.stringify([
            ["coder", "openai", { state: "ready" }], ["helper", "openai", { state: "ready" }],
        ]), "session options list each template with its readiness", options.templates);
        // A gateway slower than the bound delays the answer by the bound
        // alone, which then lists no account and evaluates no template.
        const slowStatus = delay_ms => env.GATEWAY.fetch("http://gateway.invalid/fixture-slow-status", {
            method: "POST", headers: { "plak-gateway-key": "offline-e2e-gateway" }, body: JSON.stringify({ delay_ms }),
        });
        await slowStatus(4_000);
        const asked = Date.now();
        client.req(101, { op: "session_options" });
        const slow = (await client.read(frame => frame.id === 101, "slow session options")).outcome.ok?.options;
        const waited = Date.now() - asked;
        await slowStatus(0);
        check(waited < 3_500 && slow?.accounts === undefined && slow?.templates?.length === 2
            && slow.templates.every(row => row.readiness.state === "not_evaluated"),
        "a slow gateway leaves the templates unevaluated", { waited, slow });
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        const node = created.node;
        client.req(2, { op: "attach", node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;

        const prompt = (id, text) => client.req(id, { op: "intent", attachment, client_id: crypto.randomUUID(),
            blobs: [], intent: { kind: "prompt", body: { text, images: [] } } });
        const intent = (id, body, client_id) => client.req(id, { op: "intent", attachment, intent: body, blobs: [],
            ...(client_id ? { client_id } : {}) });
        const answer = async (id, what) => (await client.read(frame => frame.id === id, what)).outcome;

        // A line with no committed turn has nothing to compact.
        intent(30, { kind: "compact" });
        check((await answer(30, "early compact"))?.refused?.refusal === "session_unavailable",
            "nothing to compact before the first turn");
        prompt(3, "hello there");
        check((await client.read(frame => frame.id === 3, "prompt receipt")).outcome.ok?.answer === "accepted",
            "prompt accepted");
        await client.read(hasText("echo hello there"), "committed answer");
        check(client.all.some(frame => frame.observation?.kind === "transcript_stream"
            || (frame.frame === "snapshot" && (frame.live_rows ?? []).length > 0)), "transcript streamed live");
        console.log("e2e: prompt answered");

        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false, "first turn idle");
        // The wire's stop reaches the root's Line through Home; this line has
        // no reachable runner, so the Line answers rather than Home refusing.
        intent(33, { kind: "stop_processes", body: { id: null, interrupt: false } });
        const stopAnswer = await answer(33, "stop processes");
        check(stopAnswer?.ok?.answer === "accepted" || stopAnswer?.refused?.refusal === "session_unavailable",
            "the Line answered the wire's stop", stopAnswer);
        console.log("e2e: stop_processes " + JSON.stringify(stopAnswer));
        // Two more turns give the compaction a range to summarize.
        for (const [id, text] of [[34, "second turn"], [35, "third turn"]]) {
            prompt(id, text);
            await client.read(hasText("echo " + text), text);
            await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
                text + " idle");
        }
        // Manual compaction runs once the line is idle; the next turn waits
        // for its single dispatch and then answers from the new head.
        intent(31, { kind: "compact" });
        check((await answer(31, "compact"))?.ok?.answer === "accepted", "compact accepted");
        prompt(32, "after compact");
        await client.read(frame => frame.id === 32, "post-compact receipt");
        await client.read(hasText("echo after compact"), "answer after compaction", 60_000);
        // The facade answered the one recorded operation before the turn ran.
        const { roster: rootRoster } = await objectStub(env.TREE, "tree:" + node.tree_id)
            .attach({ node: node.agent_id, conn: "e2e", cursor: null });
        const rootLine = objectStub(env.LINE, "line:" + rootRoster[0].line_id);
        const compactions = await rootLine.compactions();
        check(compactions.length === 1 && compactions[0].outcome === "compacted"
            && (await counts(env)).summaries === 1, "one manual compaction compacted by the facade", compactions);
        console.log("e2e: manual compaction outcome " + compactions[0].outcome);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "post-compact idle");
        console.log("e2e: compaction settled and the next turn ran");
        client.frames.splice(0, client.frames.length);
        prompt(4, "stall please");
        await client.read(frame => frame.id === 4, "stall receipt");
        await client.read(frame => frame.observation?.body?.phase === "admitted", "stalled turn admitted");
        await client.read(frame => frame.observation?.kind === "transcript_stream"
            || (frame.frame === "snapshot" && (frame.live_rows ?? []).some(row => row.len > 0)), "live stream before stop");
        // The stalled reply sends no more text, so the resync's own baseline
        // must carry what it streamed.
        client.frames.splice(0, client.frames.length);
        intent(36, { kind: "resync_transcript", body: { scope: "root" } });
        check((await answer(36, "resync"))?.ok?.answer === "accepted", "resync accepted");
        const resynced = await client.read(frame => frame.frame === "snapshot", "resync baseline");
        check(resynced.live_rows[0]?.len === 3 && resynced.items.at(-1)?.row.text === "str",
            "a resync during a reply carries the reply", resynced);
        const late = wireClient(await openSocket(home));
        late.hello();
        await late.read(frame => frame.frame === "welcome", "late welcome");
        late.req(1, { op: "attach", node });
        const opened = await late.read(frame => frame.frame === "snapshot", "late first page");
        check(opened.live_rows[0]?.len === 3 && opened.items.at(-1)?.row.text === "str",
            "an attach during a reply carries the reply", opened);
        late.socket.close(1000);
        client.req(5, { op: "intent", attachment, intent: { kind: "interrupt" }, blobs: [] });
        check((await client.read(frame => frame.id === 5, "stop receipt")).outcome.ok?.answer === "accepted", "stop accepted");
        await client.read(frame => frame.observation?.body?.phase === "cancelled", "cancelled terminal");
        console.log("e2e: stopped mid-turn");

        // The watched list shows a usage limit until the next prompt starts.
        client.req(37, { op: "watch_sessions", include_archived: false });
        check((await answer(37, "watch"))?.ok?.answer === "watching", "watching the list");
        const watched = async (what, predicate) => {
            const mine = row => row.session === created.session && predicate(row);
            return (await client.read(frame => frame.frame === "directory" && frame.rows.some(mine), what)).rows.find(mine);
        };
        const promptedAt = Math.floor(Date.now() / 1000);
        prompt(38, "quota please");
        const { attention, updated_at } = await watched("usage limit", row => row.attention.length > 0);
        check(JSON.stringify(attention) === JSON.stringify([{ reason: "usage_limit", account: "openai", since: updated_at }])
            && updated_at >= promptedAt, "the list names the account and when its limit began", { attention, updated_at });
        client.frames.splice(0, client.frames.length);
        prompt(39, "after the limit");
        await watched("limit cleared", row => row.attention.length === 0 && row.activity === "busy");
        await client.read(hasText("echo after the limit"), "answer after the limit");
        await watched("idle after the limit", row => row.attention.length === 0 && row.activity === "idle");
        console.log("e2e: listed and cleared a usage limit");

        const again = wireClient(await openSocket(home));
        again.hello();
        await again.read(frame => frame.frame === "welcome", "reconnect welcome");
        again.req(1, { op: "attach", node });
        check((await again.read(frame => frame.id === 1, "reattach")).outcome.ok?.answer === "attached", "reattached");
        await again.read(hasText("echo hello there"), "reconnected transcript");
        // The session was created with no profile named. Its row names the
        // default's profile and is resident: a client opens it without a wake.
        again.req(2, { op: "list_sessions" });
        const listed = (await again.read(frame => frame.id === 2, "directory")).outcome.ok?.rows
            ?.find(row => row.session === created.session);
        check(listed?.profile === "main" && listed.residency === "resident",
            "a listed session names its profile and is resident", listed);
        again.socket.close(1000);
        console.log("e2e: reconnected");

        // Follow-ups queue behind a running turn with stable ids and
        // revisions; edits are compare-and-set. An interrupt pauses the
        // drain, and the queue drains in its edited order once resumed.
        client.frames.splice(0, client.frames.length);
        prompt(40, "stall for the queue");
        await client.read(frame => frame.id === 40, "queue stall receipt");
        await client.read(frame => frame.observation?.body?.phase === "admitted", "queue stall admitted");
        const followUp = (id, text) => intent(id, { kind: "follow_up", body: { text, images: [] } },
            crypto.randomUUID());
        followUp(41, "first queued");
        check((await answer(41, "first follow-up"))?.ok?.answer === "accepted", "first follow-up accepted");
        followUp(42, "second queued");
        check((await answer(42, "second follow-up"))?.ok?.answer === "accepted", "second follow-up accepted");
        const queueOf = async (what, predicate) => (await client.read(frame =>
            frame.observation?.kind === "queue_snapshot" && predicate(frame.observation.body.items), what)).observation.body;
        const texts = items => items.map(item => item.text).join("|");
        const two = await queueOf("both follow-ups queued", items => texts(items) === "first queued|second queued");
        check(two.drain === "live_auto_drain" && two.items.every(item => item.revision === 1), "fresh queue", two);
        const [first, second] = two.items;
        intent(43, { kind: "compact" });
        check((await answer(43, "busy compact"))?.refused?.refusal === "session_unavailable",
            "compaction waits for an idle line");
        const verdict = async (id, what) => (await client.read(frame =>
            (frame.observation?.kind === "queue_edit_applied" || frame.observation?.kind === "queue_edit_refused")
            && frame.observation.body.id === id, what)).observation.kind;
        intent(44, { kind: "edit_queued", body: { id: second.id, revision: 1, text: "second edited" } });
        check((await answer(44, "edit"))?.ok, "edit answered");
        await queueOf("edited queue", items => items[1]?.text === "second edited" && items[1].revision === 2
            && items[1].id === second.id);
        check(await verdict(second.id, "edit verdict") === "queue_edit_applied", "edit applied");
        intent(45, { kind: "edit_queued", body: { id: second.id, revision: 1, text: "stale" } });
        check((await answer(45, "stale edit"))?.ok, "stale edit answered");
        check(await verdict(second.id, "stale verdict") === "queue_edit_refused", "a stale revision is refused");
        intent(46, { kind: "send_queued_now", body: { id: second.id, revision: 2 } });
        check((await answer(46, "send now"))?.ok, "send now answered");
        await queueOf("promoted queue", items => texts(items) === "second edited|first queued");
        check(await verdict(second.id, "send-now verdict") === "queue_edit_applied", "send now applied");
        intent(47, { kind: "delete_queued", body: { id: first.id, revision: 1 } });
        check((await answer(47, "delete"))?.ok, "delete answered");
        await queueOf("pruned queue", items => texts(items) === "second edited");
        check(await verdict(first.id, "delete verdict") === "queue_edit_applied", "delete applied");
        intent(48, { kind: "interrupt" });
        check((await answer(48, "queue stop"))?.ok?.answer === "accepted", "queue stall stopped");
        const paused = (await client.read(frame => frame.observation?.kind === "queue_snapshot"
            && frame.observation.body.drain === "restored_paused", "interrupt pauses the drain")).observation.body;
        check(texts(paused.items) === "second edited", "the paused queue keeps its item", paused);

        // The queue changes while a device's attach reads it, and the reads
        // of 64 other sessions follow. The device gets the change alone.
        const ours = new Set(lineNames);
        const others = await Promise.all(Array.from({ length: 8 }, async () => {
            const reader = wireClient(await openSocket(home));
            reader.hello();
            await reader.read(frame => frame.frame === "welcome", "another reader's welcome");
            const nodes = [];
            for (let id = 1; id <= 8; id++) {
                reader.req(id, { op: "new_session", request_id: crypto.randomUUID(),
                    runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
                const { ok } = (await reader.read(frame => frame.id === id, "another session")).outcome;
                check(ok?.answer === "created", "another session created", ok);
                nodes.push(ok.node);
            }
            return { reader, nodes };
        }));
        const isQueue = frame => frame.observation?.kind === "queue_snapshot";
        const edit = async (id, revision, text) => {
            intent(id, { kind: "edit_queued", body: { id: second.id, revision, text } });
            check((await answer(id, "paused edit"))?.ok, "paused edit answered");
            check(await verdict(second.id, "paused edit verdict") === "queue_edit_applied", "paused edit applied");
            return (await queueOf("the edit shown", items => texts(items) === text)).items[0].revision;
        };
        const revision = await edit(91, paused.items[0].revision, "earlier");
        const device = wireClient(await openSocket(home));
        device.hello();
        await device.read(frame => frame.frame === "welcome", "the slow device's welcome");
        await rootLine.holdQueueRead();
        device.req(1, { op: "attach", node });
        await rootLine.queueReadMade();
        await edit(92, revision, "second edited");
        await Promise.all(others.map(async ({ reader, nodes }) => {
            for (const [at, node] of nodes.entries()) {
                reader.req(20 + at, { op: "attach", node });
                const { ok } = (await reader.read(frame => frame.id === 20 + at, "another attach")).outcome;
                await reader.read(frame => isQueue(frame) && frame.attachment === ok.attachment, "another queue");
            }
            reader.socket.close(1000);
        }));
        await rootLine.sendQueueRead();
        await device.read(isQueue, "the slow device's queue");
        await sleep(200);
        const shown = device.all.filter(isQueue).map(frame => texts(frame.observation.body.items));
        check(shown.every(text => text === "second edited"), "a slow attach shows the newest queue", shown);
        device.socket.close(1000);
        for (const name of lineNames) if (!ours.has(name)) lineNames.delete(name);
        console.log("e2e: a slow attach kept a newer queue");

        intent(90, { kind: "resume_queue_drain" });
        check((await answer(90, "resume"))?.ok?.answer === "accepted", "resume accepted");
        await client.read(hasText("echo second edited"), "edited follow-up drained", 60_000);
        await queueOf("drained queue", items => items.length === 0);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "queue drained idle");
        check(!client.all.some(frame => JSON.stringify(frame).includes("echo first queued")),
            "a deleted follow-up never runs");
        console.log("e2e: queue edited, promoted, deleted and drained");

        // Operator mail to the idle root starts a turn under its draft id.
        const mailId = crypto.randomUUID();
        intent(49, { kind: "mail_topology_node", body: { agent_id: node.agent_id, message: "mail for root",
            urgent: false } }, mailId);
        check((await answer(49, "root mail"))?.ok?.answer === "accepted", "root mail accepted");
        await client.read(frame => frame.observation?.kind === "draft_accepted" && frame.client_id === mailId,
            "root mail draft accepted");
        await client.read(hasText("echo mail for root"), "root mail answered", 60_000);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "mail turn idle");
        console.log("e2e: operator mail reached the root");

        // Settled root turns reach Home's history index, and the root's
        // history tools read it back through Home.
        const history = async (tool, args) => JSON.parse(await home.historyTool({ tool, arguments: args }));
        let indexed;
        for (const end = Date.now() + 20_000; ; await new Promise(resolve => setTimeout(resolve, 250))) {
            indexed = (await history("sessions_search", { query: "hello" })).ok?.matches ?? [];
            if (indexed.some(match => match.role === "assistant") || Date.now() > end) break;
        }
        check(indexed.some(match => match.role === "user" && match.session_id === created.session)
            && indexed.some(match => match.role === "assistant" && match.snippet.includes("[hello]")),
        "the root's prompt and answer were indexed", indexed);
        const read = (await history("sessions_read", { session: created.session })).ok;
        check(read?.turns?.some(turn => turn.text === "echo hello there"), "sessions_read returns the answer", read);
        prompt(60, "recall what we said");
        await client.read(frame => frame.id === 60, "recall receipt");
        await client.read(hasText("[hello]"), "model searched its session history", 60_000);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "recall turn idle");
        // The history tools are deferred: the root offers `tool_search`
        // and `tool_call`, and the model reached `sessions_search` through
        // `tool_call`.
        check((await counts(env)).rounds.some(round => round.call === "tool_call"
            && ["tool_search", "tool_call"].every(name => round.tools.includes(name))
            && !round.tools.some(name => name.startsWith("sessions_"))),
        "the root line offers its history tools through discovery");
        console.log("e2e: session history indexed and searched by the model");

        // A three-round turn with a tool call in each of its first two
        // rounds. Each round's prose and tool row reach the socket while the
        // turn runs; the last round is held after its first text chunk, which
        // streams as its own live row. Nothing is duplicated or lost.
        await midTurnTools(env, client, prompt, node);

        // The child is held mid-turn while its transcript opens on the root
        // attachment.
        await holdChildren(env, "all");
        const tree = objectStub(env.TREE, "tree:" + node.tree_id);
        prompt(6, "spawn a helper and wait for it");
        await client.read(frame => frame.id === 6, "spawn receipt");
        for (const end = Date.now() + 30_000; !((await counts(env)).held > 0); await sleep(100)) {
            check(Date.now() < end, "the child's first round was held", await counts(env));
        }
        const { roster: running } = await tree.attach({ node: node.agent_id, conn: "e2e", cursor: null });
        const childId = running.find(row => row.agent_id !== node.agent_id)?.agent_id;
        check(childId, "the held child is in the roster", running);
        const isChild = frame => scopeOf(frame)?.agent === childId;
        intent(80, { kind: "open_agent_transcript", body: { agent_id: childId } });
        check((await answer(80, "open child transcript"))?.ok?.answer === "accepted", "child transcript opened");
        const childSnapshot = await client.read(frame => frame.frame === "snapshot" && isChild(frame),
            "child transcript snapshot");
        check(childSnapshot.attachment === attachment, "the child snapshot rides the root attachment", childSnapshot);
        client.req(81, { op: "attachment_status", attachment });
        check((await answer(81, "root status"))?.ok, "the root stays attached while the child is open");
        check(await tree.rootTurn() !== null, "the root turn is still running");
        check(!client.all.some(frame => frame.frame === "detached"), "opening a child never detaches the root");
        // Another client opens the same agent, and reads its live state.
        const peer = wireClient(await openSocket(home));
        peer.hello(["agent_updates", "unknown"]);
        check(JSON.stringify((await peer.read(frame => frame.frame === "welcome", "peer welcome")).caps)
            === '["agent_updates"]', "the welcome names what both sides know");
        peer.req(1, { op: "attach", node });
        const peerAttachment = (await peer.read(frame => frame.id === 1, "peer attach")).outcome.ok.attachment;
        const peerIntent = (id, body) => peer.req(id, { op: "intent", attachment: peerAttachment, intent: body, blobs: [] });
        peerIntent(2, { kind: "open_agent_transcript", body: { agent_id: childId } });
        check((await peer.read(frame => frame.id === 2, "peer open")).outcome?.ok?.answer === "accepted",
            "a second viewer opens the same agent");
        await peer.read(frame => frame.frame === "snapshot" && isChild(frame), "the peer's own child snapshot");
        peerIntent(6, { kind: "refresh_topology_tree" });
        await peer.read(frame => frame.observation?.kind === "topology_navigator_snapshot", "the peer's agent tree");
        const peerShows = async (predicate, what) => {
            for (const end = Date.now() + 30_000; !predicate(agentScreen(peer, childId)); await sleep(50)) {
                check(Date.now() < end, "timed out waiting for " + what, agentScreen(peer, childId));
            }
        };
        await peerShows(({ doing }) => doing === "Thinking", "what the held child does now");
        peerIntent(3, { kind: "open_agent_transcript", body: { agent_id: "c-missing" } });
        check((await peer.read(frame => frame.id === 3, "missing open")).outcome?.refused?.refusal === "unknown_node",
            "an agent outside the tree is an unknown node");
        // The child runs on to its result; its last round stays held, so it is
        // still mid-turn when stop-all closes it below. Its rows reach the
        // open view when that turn ends.
        await holdChildren(env, "final");
        console.log("e2e: child transcript opened on the root attachment while both turns run");
        try {
            await client.read(hasText("child answered"), "root answer after the child", 60_000);
        } catch (error) {
            console.log("e2e: gateway rounds " + JSON.stringify(await counts(env)));
            throw error;
        }
        const { roster } = await tree.attach({ node: node.agent_id, conn: "e2e", cursor: null });
        const child = roster.find(row => row.agent_id !== node.agent_id);
        check(child, "child is in the roster", roster);
        const seen = await counts(env);
        const calls = seen.rounds.map(round => round.call).filter(Boolean);
        for (const name of ["spawn_agent", "message_agent", "wait_agents", "submit_result"]) {
            check(calls.includes(name), "model called " + name, seen.rounds);
        }
        check(seen.invalid === 0, "gateway saw only valid requests", seen);
        check(seen.dispatches === seen.rounds.length && seen.reservations >= seen.dispatches,
            "one dispatch per round", seen);
        console.log("e2e: child spawned, mailed and waited: " + JSON.stringify(seen.rounds));

        // The navigator re-reads the committed tree on every refresh.
        const refresh = async (id, what) => {
            intent(id, { kind: "refresh_topology_tree" });
            check((await answer(id, what))?.ok?.answer === "accepted", what + " answered");
            return (await client.read(frame => frame.observation?.kind === "topology_navigator_snapshot",
                what)).observation.body;
        };
        const before = await refresh(50, "topology refresh");
        check(before.tree_id === node.tree_id && before.nodes[0].agent_id === node.agent_id
            && before.nodes.some(row => row.agent_id === child.agent_id), "the tree view lists root and child", before);
        const repeat = await refresh(51, "unchanged refresh");
        check(repeat.revision === before.revision, "a refresh answers without a new revision", repeat);
        // A message to the child is accepted once, whichever client sends it
        // again, and its parent's transcript says so.
        const childMail = { kind: "mail_topology_node", body: { agent_id: child.agent_id, message: "hi child",
            urgent: false } };
        const childMailId = crypto.randomUUID();
        intent(52, childMail, childMailId);
        const mailed = (await answer(52, "child mail"))?.ok;
        check(mailed?.answer === "accepted" && !mailed.duplicate, "child mail accepted", mailed);
        peer.req(5, { op: "intent", attachment: peerAttachment, intent: childMail, blobs: [], client_id: childMailId });
        const resent = (await peer.read(frame => frame.id === 5, "child mail again")).outcome.ok;
        check(resent?.answer === "accepted" && resent.duplicate, "the same message is accepted once", resent);
        const told = `message from the user to ${child.agent_id} · hi child`;
        const toldRoot = await client.read(hasText(told), "the parent's transcript names the message");
        check(rowsOf(toldRoot).filter(item => item.row?.text === told).length === 1, "one line for one message");
        // The child had submitted its result, so the message waits for that turn
        // to end and starts the next, whose model reads it.
        await holdChildren(env, null);
        const patch = await client.read(frame => frame.observation?.kind === "transcript_patch" && isChild(frame),
            "live child transcript patch");
        check(patch.attachment === attachment && patch.observation.body.from_revision === childSnapshot.revision.revision
            && patch.observation.body.to_revision > childSnapshot.revision.revision,
        "the child patch continues from its snapshot on the root attachment", patch.observation.body);
        const heard = frame => isChild(frame) && rowsOf(frame).some(item => item.row?.text === "heard hi child");
        await client.read(heard, "the child's answer to the message", 60_000);
        await peer.read(heard, "the child's answer on the peer");
        // It ends idle, with the same rows on both, which patches brought.
        await peerShows(({ rows, doing }) => !doing && rows === agentScreen(client, childId).rows,
            "the idle child's transcript as the other client shows it");
        check(agentScreen(peer, childId).patches > 0, "patches bring the child's rows to the peer");
        // Only the client that named `agent_updates` got the new frames.
        const got = (reader, kind) => reader.all.some(frame => frame.observation?.kind === kind);
        check(got(peer, "agent_transcript_stream"), "the child's text streams to the peer");
        check(!got(client, "agent_transcript_stream") && !got(client, "agent_activity"),
            "a client that names nothing gets neither");
        console.log("e2e: the child read the user's message and answered both clients");
        // Another message starts it again; that turn is held for the stop.
        const { held } = await counts(env);
        await holdChildren(env, "final");
        intent(55, { ...childMail, body: { ...childMail.body, message: "one more" } }, crypto.randomUUID());
        check((await answer(55, "second child mail"))?.ok?.answer === "accepted", "second child mail accepted");
        for (const end = Date.now() + 30_000; !((await counts(env)).held > held); await sleep(100)) {
            check(Date.now() < end, "the child's next turn was held", await counts(env));
        }
        intent(53, { kind: "interrupt_topology_node", body: { agent_id: child.agent_id } });
        check((await answer(53, "child interrupt"))?.ok?.answer === "accepted", "child interrupt accepted");
        intent(54, { kind: "stop_all_topology" });
        check((await answer(54, "stop all"))?.ok?.answer === "accepted", "stop all accepted");
        // A child closed mid-turn shows interrupted until its Line confirms.
        let after;
        for (let id = 200, end = Date.now() + 20_000; ; id++) {
            after = await refresh(id, "refresh after stop all");
            const row = after.nodes.find(node => node.agent_id === child.agent_id);
            if (row?.status === "closed" || Date.now() > end) break;
            await new Promise(resolve => setTimeout(resolve, 500));
        }
        const stopped = after.nodes.find(row => row.agent_id === child.agent_id);
        check(stopped?.attempt_status === "closed" && !stopped.active_turn
            && after.nodes[0].status !== "closed", "stop-all closed every child", after);
        console.log("e2e: topology refreshed, child interrupted and stopped: " + stopped.status);
        await holdChildren(env, null);

        // Expanding a call reads it from the history of the session that made
        // it, a closed child's included.
        const callOf = (scoped, name) => {
            for (const frame of client.all) {
                if (!scoped(frame)) continue;
                const row = rowsOf(frame).find(item => item.row?.kind === "tool" && item.row.name === name);
                if (row) return row.row.call_id;
            }
            return undefined;
        };
        let childCall;
        for (const end = Date.now() + 20_000; !(childCall = callOf(isChild, "submit_result")); await sleep(250)) {
            check(Date.now() < end, "the child's submit_result row reached its open transcript");
        }
        const rootCall = callOf(frame => scopeOf(frame) === "root", "spawn_agent");
        check(rootCall, "the root's spawn_agent row was shown");
        const detail = async (id, call_id, agent_id, session_id = created.session) => {
            intent(id, { kind: "request_call_detail", body: { session_id, call_id,
                ...(agent_id ? { agent_id } : {}) } });
            const outcome = await answer(id, "call detail " + id);
            if (!outcome?.ok) return outcome;
            check(outcome.ok.answer === "accepted", "call detail accepted", outcome);
            const body = (await client.read(frame => frame.observation?.kind === "call_detail"
                && frame.observation.body.call_id === call_id
                && (frame.observation.body.agent_id ?? null) === (agent_id ?? null), "call detail " + id)).observation.body;
            check(body.session_id === created.session, "the answer names the attached session", body);
            return body.outcome;
        };
        const rootDetail = await detail(82, rootCall);
        check(rootDetail.detail?.source === "canonical" && rootDetail.detail.input.includes("helper")
            && rootDetail.detail.output.length > 0, "the root call's canonical input and output", rootDetail);
        const childDetail = await detail(83, childCall, childId);
        check(childDetail.detail?.source === "canonical" && childDetail.detail.input.includes("pong")
            && !childDetail.detail.input_truncated, "the child call's canonical input", childDetail);
        check(typeof (await detail(84, rootCall, childId)).unavailable?.reason === "string",
            "a root call is not in the child's history");
        check(typeof (await detail(85, crypto.randomUUID())).unavailable?.reason === "string",
            "an unknown call is unavailable");
        check(typeof (await detail(86, childCall, "c-missing")).unavailable?.reason === "string",
            "an agent outside the tree is unavailable");
        check((await detail(87, rootCall, null, crypto.randomUUID()))?.refused?.refusal === "unknown_session",
            "a call of another session is refused");
        console.log("e2e: root and child call details read from their own histories");

        intent(88, { kind: "close_agent_transcript" });
        check((await answer(88, "close child transcript"))?.ok?.answer === "accepted", "child transcript closed");
        peerIntent(4, { kind: "open_agent_transcript", body: { agent_id: childId } });
        check((await peer.read(frame => frame.id === 4, "peer reopen")).outcome?.ok?.answer === "accepted",
            "a client opens the agent again after another closed it");
        await peer.read(frame => frame.frame === "snapshot" && isChild(frame), "peer child snapshot");
        peer.socket.close(1000);

        // Deleting the session erases the Tree's and every Line's storage
        // and alarm once each line's close settles.
        check(lineNames.size >= 2, "the root and child lines ran", [...lineNames]);
        client.req(70, { op: "delete_session", session: created.session });
        check((await client.read(frame => frame.id === 70, "delete receipt")).outcome.ok?.answer === "deleted",
            "the idle session is deleted");
        const empty = ({ tables, keys, alarm }) => tables === 0 && keys === 0 && alarm === null;
        let left;
        for (const end = Date.now() + 30_000; ; await new Promise(resolve => setTimeout(resolve, 250))) {
            left = { tree: await tree.stored() };
            for (const name of lineNames) left[name] = await objectStub(env.LINE, name).stored();
            if (Object.values(left).every(empty) || Date.now() > end) break;
        }
        check(Object.values(left).every(empty), "a deleted session's objects hold no storage", left);
        check((await home.directory(browser())).rows.every(row => row.body?.session !== created.session),
            "the deleted session left the directory");
        console.log("e2e: a deleted session's Tree and " + lineNames.size + " Lines hold no storage");

        client.socket.close(1000);
        await forkScenario(home);
    },
};

// A `code-mode-js` root whose Code Mode cell spawns a child, lists the tree and
// waits for the child: each nested call shows as its own row under the
// `exec` call while the cell runs and again on a fresh attach, the
// `wait` that continues the yielded cell adds its rows to the same cell,
// the attach names the line's presentation, the turn ends on text, and no
// second root turn follows.
export const cellwait = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const settings = { ...SETTINGS, templates: { ...SETTINGS.templates,
            coder: { ...SETTINGS.templates.coder, composition: "code-mode-js" } } };
        const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(settings)).body);
        check(put.status === 204, "settings with a code-mode-js root pushed", put.status);
        const staged = await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body);
        check(staged.status === 204, "preview runner pin staged", staged.status);
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        client.req(2, { op: "attach", node: created.node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;
        // The child's rounds wait, so the cell is observably mid-call.
        await holdChildren(env, "all");
        const from = client.all.length;
        let live;
        try {
            client.req(3, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text: "cellwait for a helper", images: [] } } });
            check((await client.read(frame => frame.id === 3, "prompt receipt")).outcome.ok?.answer === "accepted",
                "prompt accepted");
            // While the cell waits on its child, the root's rows show the
            // exec call and, under it, the settled spawn and list and
            // the wait still running.
            for (const end = Date.now() + 30_000; ; await sleep(50)) {
                const rows = client.all.slice(from).filter(frame => scopeOf(frame) === "root")
                    .flatMap(rowsOf).map(item => item.row).filter(row => row?.kind === "tool");
                const latest = new Map(rows.map(row => [row.call_id, row]));
                const exec = [...latest.values()].find(row => row.name === "exec");
                const children = exec ? [...latest.values()].filter(row => row.parent_call_id === exec.call_id) : [];
                const state = name => children.find(row => row.name === name)?.state;
                if (state("spawn_agent") === "succeeded" && state("list_agents") === "succeeded"
                    && state("wait_agents") === "running") {
                    live = { exec, children };
                    break;
                }
                check(client.socket.readyState === WebSocket.OPEN && Date.now() < end,
                    "the cell's nested rows while it runs", rows.slice(-8));
            }
            check(live.children.every(row => row.cell_id && row.cell_id === live.children[0].cell_id
                && !row.cell_id.includes(" ")), "one cell owns the nested rows", live.children);
            check(!client.all.slice(from).some(frame => frame.observation?.kind === "set_busy"
                && frame.observation.body === false), "the root turn is still running");
            // Keep the child held until the cell has yielded its 500ms exec
            // window and the model has issued wait, so a fast child cannot
            // complete inside exec before the yield fires.
            for (const end = Date.now() + 30_000; ; await sleep(50)) {
                const { rounds } = await counts(env);
                if (rounds.some(round => round.call === "wait")) break;
                check(client.socket.readyState === WebSocket.OPEN && Date.now() < end,
                    "the yielded cell issued wait while the child was held", rounds);
            }
        } finally {
            await holdChildren(env, null);
        }
        await client.read(hasText("cell waited"), "the cell's answer", 60_000);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "the root turn idle");
        // A host wake would start its root turn well within this.
        await sleep(3000);
        const { rounds } = await counts(env);
        const waited = rounds.find(round => round.call === null && round.output?.includes("pong"));
        check(rounds.some(round => round.call === "exec") && rounds.some(round => round.call === "wait")
            && waited, "the yielded cell took the child's result through wait", rounds);
        const woken = rounds.filter(round => round.prompt.includes("sub-agent results arrived"));
        check(woken.length === 0, "no second root turn after the cell took the result", woken);
        client.socket.close(1000);

        // A fresh attach reads the same rows, settled, and the binding.
        const fresh = wireClient(await openSocket(home));
        fresh.hello();
        await fresh.read(frame => frame.frame === "welcome", "fresh welcome");
        fresh.req(1, { op: "attach", node: created.node });
        await fresh.read(frame => frame.id === 1, "fresh attach");
        const snapshot = await fresh.read(frame => frame.frame === "snapshot" && frame.scope === "root",
            "fresh snapshot");
        const tools = rowsOf(snapshot).map(item => item.row).filter(row => row?.kind === "tool");
        const execs = tools.filter(row => row.name === "exec");
        check(execs.length === 1 && execs[0].call_id === live.exec.call_id, "one exec row", tools);
        const children = tools.filter(row => row.parent_call_id === live.exec.call_id);
        check(JSON.stringify(children.map(row => [row.name, row.state, row.cell_id]))
            === JSON.stringify(["spawn_agent", "list_agents", "wait_agents"]
                .map(name => [name, "succeeded", live.children[0].cell_id])),
            "the nested rows after a fresh attach, in call order under the cell", children);
        check(JSON.stringify(children.map(row => row.call_id))
            === JSON.stringify(live.children.map(row => row.call_id)), "the same nested calls", children);
        check(execs[0].subject === "3 tools", "the exec row counts its nested calls", execs[0]);
        const binding = await fresh.read(frame => frame.observation?.kind === "binding", "fresh binding");
        check(binding.observation.body.effective_presentation === "code-mode-js"
            && binding.observation.body.composition === "code-mode-js", "the attach names the line's presentation",
            binding.observation.body);
        console.log("cellwait: nested rows live and on attach: " + JSON.stringify({ exec: execs[0], children,
            binding: binding.observation.body }));
        fresh.socket.close(1000);
    },
};

// A root line whose configure is refused: the prompt ends in a failed turn
// that names the refusal, the session goes idle, and it can be deleted.
export const refused = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const settings = { ...SETTINGS,
            profiles: { ...SETTINGS.profiles, broken: { root: "badxai", working_set: [] } },
            templates: { ...SETTINGS.templates, badxai: { ...template("Unreviewed xAI model", []),
                account: "xai-api", model: "grok-not-reviewed" } } };
        const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(settings)).body);
        check(put.status === 204, "settings pushed", put.status);
        check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(), profile: "broken",
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        client.req(2, { op: "attach", node: created.node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;
        client.req(3, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
            intent: { kind: "prompt", body: { text: "hello refused", images: [] } } });
        check((await client.read(frame => frame.id === 3, "prompt receipt")).outcome.ok?.answer === "accepted",
            "prompt accepted");
        const reason = "prompt was not admitted: model is not a reviewed xAI API model";
        const failed = await client.read(frame => rowsOf(frame).some(item => item.row?.text === reason),
            "the refusal in the transcript", 60_000);
        const row = rowsOf(failed).find(item => item.row?.text === reason).row;
        check(row.kind === "notice" && row.tone === "error" && row.scope === "turn"
            && row.remedy?.code === "recover_session", "the refused turn's error row", row);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "refused turn idle");
        let deleted;
        for (const end = Date.now() + 30_000; ; await sleep(250)) {
            client.req(4, { op: "delete_session", session: created.session });
            deleted = (await client.read(frame => frame.id === 4, "delete receipt")).outcome;
            if (deleted.ok || Date.now() > end) break;
        }
        check(deleted.ok?.answer === "deleted", "the refused session is deleted", deleted);
        client.socket.close(1000);
        console.log("e2e: a refused root line failed its turn visibly and its session was deleted");
    },
};

// Creates a session, lets `refuse` leave its Tree or root Line on storage
// this build refuses and name it, resets that object, deletes the session
// and checks that each object named in `erased` holds no storage.
// Creates a session and returns its wire client, its creation reply, its
// root line's object name and a factory for each of its Tree and root Line
// stubs. A reset breaks the stubs that reached the object, so each use
// opens one.
async function openSession(env) {
    const home = objectStub(env.HOME, "home");
    const put = await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
        new Response(JSON.stringify(SETTINGS)).body);
    check(put.status === 204, "settings pushed", put.status);
    check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
        new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
    const client = wireClient(await openSocket(home));
    client.hello();
    await client.read(frame => frame.frame === "welcome", "welcome");
    client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
        runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
    const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
    check(created?.answer === "created", "session created", created);
    for (const end = Date.now() + 10_000; lineNames.size === 0 && Date.now() < end;) await sleep(50);
    check(lineNames.size === 1, "the root line started", [...lineNames]);
    const [name] = lineNames;
    const line = () => objectStub(env.LINE, name);
    const tree = () => objectStub(env.TREE, "tree:" + created.node.tree_id);
    return { client, created, name, line, tree };
}

// An object that cannot answer reads as unanswered, not as a hang.
function readStored(stub) {
    return Promise.race([stub.stored().catch(error => ({ error: String(error) })),
        sleep(5_000).then(() => ({ error: "no answer" }))]);
}

const holdsNothing = ({ tables, keys, alarm }) => tables === 0 && keys === 0 && alarm === null;

// Reads each named stub until all hold nothing or `ms` passed.
async function untilErased(stubs, ms = 30_000) {
    let left;
    for (const end = Date.now() + ms; ; await sleep(250)) {
        left = Object.fromEntries(await Promise.all(Object.entries(stubs)
            .map(async ([kind, stub]) => [kind, await readStored(stub())])));
        if (Object.values(left).every(holdsNothing) || Date.now() > end) return left;
    }
}

async function deleteSession(client, created) {
    client.req(2, { op: "delete_session", session: created.session });
    check((await client.read(frame => frame.id === 2, "delete receipt")).outcome.ok?.answer === "deleted",
        "the session is deleted");
}

// Creates a session, lets `refuse` leave its root Line on storage this
// build refuses, resets the line, checks that it answers its admission with
// `reason`, deletes the session and checks that the Tree and the Line hold
// no storage.
async function deleteRefusedLine(env, refuse, reason, what) {
    const { client, created, line, tree } = await openSession(env);
    await refuse(line());
    await line().testReset().catch(() => { /* The reset breaks this call. */ });
    const admission = await line().admission();
    check(admission.kind === "refused" && admission.reason === reason, "the line answers its refusal", admission);
    await deleteSession(client, created);
    const left = await untilErased({ tree, line });
    check(Object.values(left).every(holdsNothing), what, left);
    client.socket.close(1000);
}

// A session whose root line's store is epoch 41, which no build admits,
// still deletes: the line fences what its tree sends it, so the tree's
// close settles, and erases its storage on the tree's `forget`.
export const legacy = {
    async test(_ctrl, env) {
        await deleteRefusedLine(env, async line => {
            check(await line.testPlantEpoch41(), "the line holds an epoch-41 store");
        }, "this line's session store is from an earlier runtime format epoch, which this build does not read;"
            + " the session must be deleted",
        "a deleted epoch-41 session's objects hold no storage");
        console.log("e2e: a session whose line is epoch 41 deleted and erased its Tree and Line");
    },
};

// A root line stored below the revision this build reads is refused the
// same way: its session deletes, and the tree erases it.
export const olderline = {
    async test(_ctrl, env) {
        await deleteRefusedLine(env, line => line.testPlantRevision(9),
            "this line's storage is at revision 9, older than revision 10, the oldest this build reads;"
                + " the session must be deleted",
            "a deleted session's older line and its tree hold no storage");
        console.log("e2e: a session whose line is at an older revision deleted and erased its Tree and Line");
    },
};

// A tree stored below the format this build reads fences what it is sent
// and writes nothing, its alarm writes nothing and re-arms nothing, it
// closes for deletion at once and erases itself on `forget`. It does not
// read its lines, so its line keeps its storage.
export const oldertree = {
    async test(_ctrl, env) {
        const { client, created, name, line, tree } = await openSession(env);
        await tree().testRefuse(2, 300);
        await tree().testReset().catch(() => { /* The reset breaks this call. */ });
        const contents = await tree().testContents();
        const stream = { src: name, dst: "tree:" + created.node.tree_id };
        const envelope = { proto: 1, stream, seq: 1, msg_id: "e2e-refused-tree", expect: {}, body: {} };
        const [delivery] = await tree().deliver(stream, [envelope], 0);
        check(delivery?.kind === "receipt" && delivery.body.settlement?.kind === "fenced"
            && delivery.body.proto === 1 && delivery.body.admitted_revision === 1
            && delivery.body.seq === 1 && delivery.body.msg_id === "e2e-refused-tree",
        "a refused tree answers a delivery fenced", delivery);
        check(await tree().testContents() === contents, "the fenced delivery wrote nothing");
        let stored;
        for (const end = Date.now() + 10_000; ; await sleep(100)) {
            stored = await readStored(tree());
            if (stored.alarm === null || Date.now() > end) break;
        }
        check(stored.alarm === null, "the refused tree's alarm ran", stored);
        await sleep(500);
        stored = await readStored(tree());
        check(stored.alarm === null && stored.tables > 0 && await tree().testContents() === contents,
            "the refused tree's alarm wrote nothing and re-armed nothing", stored);

        await deleteSession(client, created);
        const left = await untilErased({ tree });
        check(holdsNothing(left.tree), "a deleted session's older tree holds no storage", left);
        const kept = await readStored(line());
        check(kept.tables > 0, "the refused tree left its line's storage", kept);
        client.socket.close(1000);
        console.log("e2e: a session whose tree is at an older format fenced, deleted and erased only its Tree");
    },
};

// A tree stored below the format this build reads, whose session was
// deleted before the deploy and so holds the forget marker, erases itself
// in its alarm, since no `forget` comes again. Without the marker its alarm
// writes nothing (`oldertree`).
export const forgottentree = {
    async test(_ctrl, env) {
        const { client, tree } = await openSession(env);
        await tree().testForget();
        await tree().testRefuse(2, 300);
        await tree().testReset().catch(() => { /* The reset breaks this call. */ });
        const left = await untilErased({ tree }, 10_000);
        check(holdsNothing(left.tree), "a marked refused tree's alarm erased its storage", left);
        client.socket.close(1000);
        console.log("e2e: a refused tree deleted before the deploy erased itself in its alarm");
    },
};

// A credential gateway outage longer than the line's refusal bound holds a
// root prompt without refusing the line: the transcript shows one waiting
// notice however often the line retries, interrupt withdraws the prompt,
// a prompt starts by itself once the gateway is back, and a session whose
// prompt waits deletes. The test advances each backoff instead of waiting.
export const outage = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        const gateway = down => env.GATEWAY.fetch("http://gateway.invalid/fixture-outage", {
            method: "POST", headers: { "plak-gateway-key": "offline-e2e-gateway" }, body: JSON.stringify({ down }),
        });
        check((await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body)).status === 204, "settings pushed");
        check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        await gateway(true);
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created during the outage", created);
        let id = 10;
        let session = created;
        const attach = async () => {
            client.req(++id, { op: "attach", node: session.node });
            const at = id;
            return (await client.read(frame => frame.id === at, "attach")).outcome.ok.attachment;
        };
        let attachment = await attach();
        // The session's root line, once its object has started: the first
        // session's, or the next one's.
        let first = null;
        const line = async () => {
            if (session === created && first) return env.LINE.getByName(first);
            const name = () => [...lineNames].find(name => name !== first);
            for (const end = Date.now() + 30_000; !name() && Date.now() < end;) await sleep(50);
            const found = name();
            check(found, "the root line started", [...lineNames]);
            if (session === created) first = found;
            return env.LINE.getByName(found);
        };
        const prompt = async text => {
            client.req(++id, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text, images: [] } } });
            const at = id;
            check((await client.read(frame => frame.id === at, text + " receipt")).outcome.ok?.answer === "accepted",
                text + " accepted");
        };
        const waiting = "prompt has not started: ";
        const waitingKeys = () => new Set(client.all.flatMap(frame => frame === "pong" ? [] : rowsOf(frame))
            .filter(item => item.row?.text?.startsWith(waiting)).map(item => JSON.stringify(item.key)));
        // Whether a fresh attachment's first page shows a row starting with `text`.
        const shows = async text => {
            attachment = await attach();
            const snapshot = await client.read(frame => frame.frame === "snapshot" && frame.attachment === attachment,
                "snapshot");
            return (snapshot.items ?? []).some(item => item.row?.text?.startsWith(text));
        };
        const refusal = () => client.all.some(frame => frame !== "pong"
            && rowsOf(frame).some(item => item.row?.text?.startsWith("prompt was not admitted")));

        // Longer than the refusal bound of eight failures: each due retry
        // fails again, and the prompt keeps waiting with one notice.
        await prompt("hello outage");
        let attempts = 0;
        for (let retry = 0; retry < 10; retry++) attempts = await (await line()).testRetryNow();
        check(attempts >= 10, "every due retry configured", attempts);
        const notice = await client.read(frame => rowsOf(frame).some(item => item.row?.text?.startsWith(waiting)),
            "the waiting notice");
        const row = rowsOf(notice).find(item => item.row?.text?.startsWith(waiting)).row;
        check(row.kind === "notice" && row.tone === "warning" && row.scope === "retry"
            && row.text.includes("plak keeps retrying"), "the waiting notice row", row);
        check(waitingKeys().size === 1, "one waiting notice for the prompt", [...waitingKeys()]);
        check(!refusal(), "the outage refused the line");

        // Interrupt withdraws the prompt that never started.
        client.req(++id, { op: "intent", attachment, intent: { kind: "interrupt" }, blobs: [] });
        const interrupt = id;
        check((await client.read(frame => frame.id === interrupt, "interrupt")).outcome.ok?.answer === "accepted",
            "interrupt accepted");
        await client.read(frame => frame.observation?.kind === "prompt_correlation_reset", "composer reset");
        await client.read(frame => rowsOf(frame).some(item =>
            item.row?.text === "prompt was withdrawn before it started"), "the withdrawal notice");
        check(!await shows(waiting), "the withdrawn prompt still shows as waiting");

        // A prompt during the outage starts by itself once the gateway is back.
        await prompt("after the outage");
        for (let retry = 0; retry < 2; retry++) await (await line()).testRetryNow();
        await client.read(frame => rowsOf(frame).some(item => item.row?.text?.startsWith(waiting)),
            "the second prompt's waiting notice");
        await gateway(false);
        await (await line()).testRetryNow();
        await client.read(frame => rowsOf(frame).some(item => item.row?.kind === "assistant"),
            "the second prompt's reply", 60_000);
        await client.read(frame => frame.observation?.kind === "set_busy" && frame.observation.body === false,
            "the second prompt settled", 60_000);
        check(!await shows(waiting), "the started prompt still shows as waiting");
        check(!refusal(), "the outage refused the line");

        // A session whose only open prompt waits on the outage deletes.
        await gateway(true);
        client.req(++id, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const second = id;
        session = (await client.read(frame => frame.id === second, "second created")).outcome.ok;
        check(session?.answer === "created", "second session created during the outage", session);
        attachment = await attach();
        await prompt("deleted while waiting");
        await (await line()).testRetryNow();
        await client.read(frame => rowsOf(frame).some(item => item.row?.text?.startsWith(waiting)),
            "the third prompt's waiting notice");
        client.req(++id, { op: "delete_session", session: session.session });
        const deletion = id;
        const deleted = (await client.read(frame => frame.id === deletion, "delete receipt")).outcome;
        check(deleted.ok?.answer === "deleted", "the waiting session is deleted", deleted);
        client.socket.close(1000);
        await gateway(false);
        console.log("e2e: a gateway outage held root prompts without refusal; interrupt withdrew one, "
            + "one started once the gateway returned, and a waiting session deleted");
    },
};

// A prompt that reaches the root's Line after its compaction committed the
// compacted head, but before the Tree projected that head, still runs: the
// Line queues it behind the compaction rather than fencing it on the head
// the Tree last saw.
export const compactrace = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        check((await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body)).status === 204, "settings pushed");
        check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        const node = created.node;
        client.req(2, { op: "attach", node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;
        const answer = async (id, what) => (await client.read(frame => frame.id === id, what)).outcome;
        const prompt = async (id, text) => {
            client.req(id, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text, images: [] } } });
            check((await answer(id, text + " receipt"))?.ok?.answer === "accepted", text + " accepted");
        };
        const idle = what => client.read(frame => frame.observation?.kind === "set_busy"
            && frame.observation.body === false, what, 60_000);

        // Compaction keeps the newest exchange, so the older one is its
        // range; it is long enough that a short summary shrinks the input.
        await prompt(3, "hello there " + "and more ".repeat(1000));
        await client.read(hasText("echo hello there"), "first answer");
        await idle("first turn idle");
        await prompt(6, "hello again");
        await client.read(hasText("echo hello again"), "second answer");
        await idle("second turn idle");
        const tree = objectStub(env.TREE, "tree:" + node.tree_id);
        const { roster } = await tree.attach({ node: node.agent_id, conn: "e2e", cursor: null });
        const line = objectStub(env.LINE, "line:" + roster[0].line_id);

        // The Line commits the compacted head and settles the compaction
        // while the Tree has not yet applied the facts that carry that head.
        await tree.holdFacts(true);
        try {
            client.req(4, { op: "intent", attachment, intent: { kind: "compact" }, blobs: [] });
            check((await answer(4, "compact"))?.ok?.answer === "accepted", "compact accepted");
            let compactions = [];
            for (const end = Date.now() + 30_000; compactions[0]?.outcome == null && Date.now() < end; await sleep(50)) {
                compactions = await line.compactions();
            }
            check(compactions.length === 1 && compactions[0].outcome === "compacted",
                "the compaction committed a new head", compactions);
            await prompt(5, "after the race");
        } finally {
            await tree.holdFacts(false);
        }

        const lost = "prompt was lost: no answer, refusal or withdrawal";
        const outcome = await client.read(frame => hasText("echo after the race")(frame)
            || rowsOf(frame).some(item => /^prompt was (not admitted|withdrawn)/.test(item.row?.text ?? "")),
        lost, 30_000).catch(error => { throw new Error(lost + ": " + error.message); });
        check(hasText("echo after the race")(outcome), "the prompt was refused instead of run",
            rowsOf(outcome).map(item => item.row?.text));
        await idle("the prompt's turn settled");
        client.socket.close(1000);
        console.log("e2e: a prompt that raced a compaction's head ran after it");
    },
};

// A start the root's Line refuses because a turn is still running reaches
// the client as a refusal row; it is never dropped in silence.
export const busyprompt = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        check((await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body)).status === 204, "settings pushed");
        check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
        const client = wireClient(await openSocket(home));
        client.hello();
        await client.read(frame => frame.frame === "welcome", "welcome");
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        client.req(2, { op: "attach", node: created.node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;
        const prompt = async (id, text) => {
            client.req(id, { op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
                intent: { kind: "prompt", body: { text, images: [] } } });
            check((await client.read(frame => frame.id === id, text + " receipt")).outcome.ok?.answer === "accepted",
                text + " accepted");
        };

        await prompt(3, "stall please");
        await client.read(frame => frame.observation?.body?.phase === "admitted", "stalled turn admitted");
        // A start, not a follow-up: the Line holds a running turn and refuses it.
        await prompt(4, "while busy");
        const refused = "prompt was not admitted: ";
        const notice = await client.read(frame => rowsOf(frame).some(item => item.row?.text?.startsWith(refused)),
            "the refusal of the start sent while busy", 30_000);
        const row = rowsOf(notice).find(item => item.row?.text?.startsWith(refused)).row;
        check(row.kind === "notice" && row.text.length > refused.length, "the refusal names its reason", row);
        check(!client.all.some(frame => frame !== "pong" && hasText("echo while busy")(frame)),
            "the refused start ran");
        client.req(5, { op: "intent", attachment, intent: { kind: "interrupt" }, blobs: [] });
        await client.read(frame => frame.observation?.body?.phase === "cancelled", "stall cancelled");
        client.socket.close(1000);
        console.log("e2e: a start refused by a busy root line reached the client: " + row.text);
    },
};

// A session whose account reached its limit goes on once at the reset, and
// the next time on another account the user chose.
export const accounts = {
    async test(_ctrl, env) {
        const home = objectStub(env.HOME, "home");
        check((await home.admin(owner(), { kind: "putSettings", expectedRevision: "0" },
            new Response(JSON.stringify(SETTINGS)).body)).status === 204, "settings pushed");
        check((await home.admin(owner(), { kind: "testRunnerPin", runner: "remote" },
            new Response(JSON.stringify(pin)).body)).status === 204, "runner pin staged");
        const limit = async seconds => {
            const resets_at = Math.floor(Date.now() / 1000) + seconds;
            await env.GATEWAY.fetch("http://gateway.invalid/fixture-limit", {
                method: "POST", headers: { "plak-gateway-key": "offline-e2e-gateway" },
                body: JSON.stringify({ resets_at }) });
            return resets_at;
        };
        const client = wireClient(await openSocket(home));
        client.hello(["root_account"]);
        const welcome = await client.read(frame => frame.frame === "welcome", "welcome");
        check(welcome.caps.includes("root_account"), "the host serves the root's account", welcome);
        client.req(1, { op: "new_session", request_id: crypto.randomUUID(),
            runner: { name: "remote", runner_id: pin.machine }, workspace: "/work" });
        const created = (await client.read(frame => frame.id === 1, "created")).outcome.ok;
        check(created?.answer === "created", "session created", created);
        client.req(2, { op: "attach", node: created.node });
        const attachment = (await client.read(frame => frame.id === 2, "attach")).outcome.ok.attachment;
        let id = 2;
        const ask = async (op, what) => {
            const at = ++id;
            client.req(at, op);
            const { outcome } = await client.read(frame => frame.id === at, what);
            check(outcome.ok?.answer === "accepted", what + " accepted", outcome);
        };
        const send = (kind, text) => ask({ op: "intent", attachment, client_id: crypto.randomUUID(), blobs: [],
            intent: { kind, body: { text, images: [] } } }, text);
        const account = async (wanted, what) => (await client.read(frame =>
            frame.observation?.kind === "root_account" && wanted(frame.observation.body), what)).observation.body;
        const relayed = async () => (await counts(env)).relayed;

        let resets_at = await limit(4);
        await send("prompt", "first question");
        const limited = await account(body => body.limit?.resets_at === resets_at, "the limit and its reset");
        check(JSON.stringify(limited.limit.alternatives) === '["openai/second"]', "the other account", limited);
        await ask({ op: "continue_at_reset", attachment, turn_id: limited.limit.turn_id }, "continue at the reset");
        await client.read(hasText("echo first question"), "the answer after the reset");
        check(Date.now() >= resets_at * 1000, "it waited for the reset");
        check((await relayed()).filter(sent => sent.prompt === "first question" && !sent.limited).length === 1,
            "the turn went on once", await relayed());

        resets_at = await limit(600);
        await send("prompt", "second question");
        const second = await account(body => body.limit?.resets_at === resets_at, "the second limit");
        await ask({ op: "move_root_account", attachment, from: second.account, to: "openai/second",
            turn_id: second.limit.turn_id }, "the move");
        const moved = await account(body => body.account === "openai/second", "the new account");
        check(moved.limit === undefined && moved.moving_to === undefined, "the limit stayed behind", moved);
        const snapshot = await client.read(hasText("echo second question"), "the answer on the new account");
        const users = rowsOf(snapshot).filter(item => item.row.kind === "user").map(item => item.row.text);
        check(users.at(-1) === "second question", "the notice is not the user's words", users);
        await send("prompt", "history please");
        await client.read(hasText("history: first question"), "the transcript came along");
        const [again, next, ...more] = (await relayed()).filter(sent => sent.account === "openai/second");
        check(again.prompt.startsWith("second question\n\n[harness]\n<account_notice ") && more.length === 0
            && next.prompt === "history please", "one resubmission, and one notice", await relayed());
        check((await counts(env)).invalid === 0, "the gateway declined nothing");
        client.socket.close(1000);
        console.log("e2e: a limited session went on at the reset, then on another account");
    },
};
