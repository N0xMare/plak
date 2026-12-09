// One phase of the local self-hosted persistence test, against a running
// `run.sh` host. Usage: node test.mjs seed|verify <origin> <state dir> <record>
// The owner and browser tokens are read from the state directory, never argv.
//
// `seed` checks HTTP and WebSocket readiness, the browser sign-in and the
// refusals of unauthenticated requests, pushes Home settings as the owner and
// records what the host answered. `verify` runs against a new
// workerd process over the same state and checks that the settings, their
// revision and the Home identity survived, under a newer object generation.
import { readFileSync, writeFileSync } from "node:fs";

const [phase, origin, state, record] = process.argv.slice(2);
const principal = "local@localhost";
const secret = name => readFileSync(`${state}/${name}`, "utf8").trim();
const owner = { authorization: "Bearer " + secret("owner-token") };
const browserToken = secret("browser-token");
const browser = { authorization: "Bearer " + browserToken };

function check(condition, message) {
    if (!condition) throw new Error("local host test: " + message);
}

const settings = revision => ({
    revision: 1, default_profile: { root: "coder", working_set: [] }, profiles: {},
    templates: { coder: {
        account: "openai-api", model: "example-model", composition: "direct", protocol: "auto",
        description: "Local root " + revision, max_tier: "mutate", tools: [], spawns: [], may_adopt: false,
        delegation: "explicit", requires_native_mint: false, show_model: false,
    } },
    prompts: { variant: "parity" }, principals: [principal], subagents: false, max_model_rounds: 1,
    compaction_enabled: false,
    tools: {
        web_search_max_uses: 1, web_search_allowed_domains: [],
        web_search_blocked_domains: [], x_search_allowed_handles: [],
    },
});

// The session cookie that the one-click sign-in URL sets.
async function signIn() {
    const wrong = await fetch(origin + "/?token=" + "x".repeat(43), { redirect: "manual" });
    check(wrong.status === 403 && wrong.headers.getSetCookie().length === 0, "a wrong sign-in token: " + wrong.status);
    const response = await fetch(origin + "/?token=" + browserToken, { redirect: "manual" });
    check(response.status === 302 && response.headers.get("location") === "/", "sign-in redirect: " + response.status);
    const [cookie, ...rest] = response.headers.getSetCookie();
    check(rest.length === 0 && /; HttpOnly/.test(cookie) && /; SameSite=Strict/.test(cookie), "sign-in cookie: " + cookie);
    return cookie.split(";")[0];
}

async function unauthenticated() {
    // Without the browser token the browser surface and the socket are refused.
    for (const [path, init, message] of [
        ["/api/settings", {}, "settings without a token"],
        ["/api/settings", { headers: { authorization: "Bearer " + "x".repeat(43) } }, "settings with a wrong token"],
        ["/api/settings", { headers: owner }, "settings with the owner token"],
        ["/api/settings", { headers: { cookie: "plak_local=" + "x".repeat(43) } }, "settings with a wrong cookie"],
        ["/api/gateway/status", {}, "gateway status without a token"],
        ["/", {}, "the app without a token"],
    ]) {
        const response = await fetch(origin + path, init);
        check(response.status === 401 || response.status === 403, `${message}: ${response.status}`);
    }
    const socket = new WebSocket(origin.replace(/^http/, "ws") + "/wire", { headers: { origin } });
    const opened = await new Promise(resolve => {
        socket.addEventListener("open", () => resolve(true), { once: true });
        socket.addEventListener("error", () => resolve(false), { once: true });
    });
    socket.close();
    check(!opened, "the wire socket opened without a token");
}

async function welcome(cookie) {
    const socket = new WebSocket(origin.replace(/^http/, "ws") + "/wire", { headers: { origin, cookie } });
    try {
        await new Promise((resolve, reject) => {
            socket.addEventListener("open", resolve, { once: true });
            socket.addEventListener("error", () => reject(new Error("wire socket did not open")), { once: true });
        });
        const frame = new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(new Error("no welcome frame")), 10_000);
            socket.addEventListener("message", event => {
                const parsed = JSON.parse(event.data);
                if (parsed.frame !== "welcome") return;
                clearTimeout(timer);
                resolve(parsed);
            });
            socket.addEventListener("close", () => reject(new Error("wire socket closed")), { once: true });
        });
        socket.send(JSON.stringify({ frame: "hello", proto: 14, binary_id: "local-test", caps: [] }));
        const hello = await frame;
        check(hello.proto === 14 && /^hosted:/.test(hello.state_key), "hosted welcome");
        return { stateKey: hello.state_key, generation: BigInt(hello.host_generation) };
    } finally {
        socket.close();
    }
}

async function ownerSettings() {
    const response = await fetch(origin + "/admin/settings", { headers: owner });
    check(response.status === 200, "owner settings read: " + response.status);
    return { etag: response.headers.get("etag"), document: await response.json() };
}

async function browserSettings(headers = browser) {
    const response = await fetch(origin + "/api/settings", { headers });
    check(response.status === 200, "browser settings read: " + response.status);
    return { etag: response.headers.get("etag"), body: await response.json() };
}

async function refusals() {
    // The owner surface needs the local token; the socket needs the origin.
    const noToken = await fetch(origin + "/admin/settings");
    check(noToken.status === 403, "admin without the owner token: " + noToken.status);
    const wrong = await fetch(origin + "/admin/settings", { headers: { authorization: "Bearer " + "x".repeat(43) } });
    check(wrong.status === 403, "admin with a wrong token: " + wrong.status);
    const gateway = await fetch(origin + "/api/gateway/status", { headers: browser });
    check(gateway.status === 200 || gateway.status === 503, "gateway status: " + gateway.status);
    const status = await gateway.json();
    // The fast list and each account's own read agree with the status read.
    const list = await fetch(origin + "/api/gateway/accounts", { headers: browser });
    const listed = await list.json();
    check(list.status === gateway.status && listed.gateway === status.gateway, "account list: " + list.status);
    if (status.gateway !== "reachable") return status.gateway;
    const row = ({ allowance, ...rest }) => rest;
    check(listed.accounts.length > 0 && listed.accounts.every(account => !("allowance" in account))
        && JSON.stringify(listed.accounts) === JSON.stringify(status.accounts.map(row)),
    "the account list is the status read without allowances");
    const refresh = { method: "POST", headers: { ...browser, origin } };
    for (const expected of listed.accounts) {
        for (const init of [{ headers: browser }, refresh]) {
            const one = await fetch(origin + "/api/gateway/account/" + expected.account, init);
            const body = await one.json();
            check(one.status === 200 && JSON.stringify(row(body.account)) === JSON.stringify(expected),
                "account " + expected.account + " (" + (init.method ?? "GET") + "): " + one.status);
        }
    }
    // The test key relays `anthropic` only: any other name is unknown to it.
    for (const name of ["openai", "claude/work", "nosuchprovider"]) {
        for (const init of [{ headers: browser }, refresh]) {
            const one = await fetch(origin + "/api/gateway/account/" + name, init);
            check(one.status === 404 && (await one.json()).error === "unknown_account",
                "account outside the key's scope " + name + ": " + one.status);
        }
    }
    const unsigned = await fetch(origin + "/api/gateway/account/anthropic", { method: "POST", headers: browser });
    check(unsigned.status === 403, "an account refresh without Origin: " + unsigned.status);
    return status.gateway;
}

if (phase === "seed") {
    const empty = await ownerSettings();
    check(empty.etag === '"0"' && empty.document === null, "a fresh home has no settings");
    const unlisted = await fetch(origin + "/api/settings", { headers: browser });
    check(unlisted.status === 403, "the browser is refused before it is allowlisted: " + unlisted.status);
    const put = await fetch(origin + "/admin/settings", {
        method: "PUT", headers: { ...owner, "if-match": '"0"', "content-type": "application/json" },
        body: JSON.stringify(settings("seed")),
    });
    check(put.status === 204 && put.headers.get("etag") === '"1"', "owner settings push: " + put.status);
    const stale = await fetch(origin + "/admin/settings", {
        method: "PUT", headers: { ...owner, "if-match": '"0"' }, body: JSON.stringify(settings("stale")),
    });
    check(stale.status === 412, "a stale push is refused: " + stale.status);
    const read = await browserSettings();
    check(read.etag === '"1"', "browser sees the pushed revision");
    // Refused for want of a token, now that the principal is allowlisted.
    await unauthenticated();
    const cookie = await signIn();
    check((await browserSettings({ cookie })).etag === '"1"', "the signed-in browser reads settings");
    const gateway = await refusals();
    const hello = await welcome(cookie);
    writeFileSync(record, JSON.stringify({
        stateKey: hello.stateKey, generation: String(hello.generation),
        document: (await ownerSettings()).document, gateway,
    }));
    console.log(`PASS local seed: ${hello.stateKey} generation ${hello.generation}, gateway ${gateway}`);
} else if (phase === "verify") {
    const before = JSON.parse(readFileSync(record, "utf8"));
    const after = await ownerSettings();
    check(after.etag === '"1"', "settings revision survived the restart: " + after.etag);
    check(JSON.stringify(after.document) === JSON.stringify(before.document), "settings document survived");
    check(after.document.templates.coder.description === "Local root seed", "seeded template survived");
    check((await browserSettings()).etag === '"1"', "browser allowlist survived");
    await refusals();
    await unauthenticated();
    const hello = await welcome(await signIn());
    check(hello.stateKey === before.stateKey, "the Home identity survived the restart");
    check(hello.generation > BigInt(before.generation), "the restarted Home admitted a newer generation");
    console.log(`PASS local verify: ${hello.stateKey} generation ${before.generation} -> ${hello.generation}`);
} else {
    throw new Error("usage: test.mjs seed|verify <origin> <state dir> <record>");
}
