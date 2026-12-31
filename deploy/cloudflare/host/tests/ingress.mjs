import { serveIngress } from "../src/ingress.mjs";
import { localAuth, localSignIn } from "../local/local-auth.mjs";

const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
const encoder = new TextEncoder();
const env = {
    ACCESS_ISSUER: "https://test-team.cloudflareaccess.com",
    ACCESS_BROWSER_AUD: "browser",
    ACCESS_ADMIN_AUD: "admin",
    ACCESS_ADMIN_CLIENT_ID: "owner.access",
    WEB_ORIGIN: "https://host.example.test",
};
const email = "member@example.test";
const spoof = {
    "cf-access-authenticated-user-email": "forged@example.test",
    "cf-access-client-id": "forged.access",
    "x-forwarded-user": "forged",
    "plak-principal": "forged",
    cookie: "CF_Authorization=fixture-only",
};

export function check(condition, message) {
    if (!condition) throw new Error(message);
}

function encode(bytes) {
    return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

export async function fixtures() {
    const generate = () => crypto.subtle.generateKey(
        { ...algorithm, modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]) }, true, ["sign", "verify"],
    );
    const [keys, wrongKeys] = await Promise.all([generate(), generate()]);
    const jwk = { ...await crypto.subtle.exportKey("jwk", keys.publicKey), kid: "fixture" };
    const now = Math.floor(Date.now() / 1000);
    const exp = now + 600;
    const base = { iss: env.ACCESS_ISSUER, type: "app", iat: now, exp };
    const human = { ...base, aud: env.ACCESS_BROWSER_AUD, email, sub: "human" };
    const service = { ...base, aud: env.ACCESS_ADMIN_AUD, common_name: env.ACCESS_ADMIN_CLIENT_ID, sub: "" };
    async function jwt(claims, jose = {}, key = keys.privateKey) {
        const header = encode(encoder.encode(JSON.stringify({ alg: "RS256", kid: jwk.kid, ...jose })));
        const payload = encode(encoder.encode(JSON.stringify(claims)));
        const sig = await crypto.subtle.sign(algorithm, key, encoder.encode(header + "." + payload));
        return header + "." + payload + "." + encode(new Uint8Array(sig));
    }
    const [browser, admin] = await Promise.all([jwt(human), jwt(service)]);
    const fetchKeys = (url, init) => {
        check(url === env.ACCESS_ISSUER + "/cdn-cgi/access/certs", "issuer certs URL");
        check(init.redirect === "manual" && init.cf.cacheTtlByStatus["200"] === 60, "bounded cert cache");
        return Response.json({ keys: [jwk] });
    };
    function send(path, token, init, bindings, keys = fetchKeys) {
        const headers = new Headers(spoof);
        if (token) headers.set("cf-access-jwt-assertion", token);
        for (const [name, value] of Object.entries(init?.headers ?? {})) headers.set(name, value);
        return serveIngress(new Request(new URL(path, env.WEB_ORIGIN), { ...init, headers }), { ...env, ...bindings }, keys);
    }
    return { browser, admin, human, service, exp, send, jwt, wrongKeys, fetchKeys, origin: env.WEB_ORIGIN };
}

export async function testIngress() {
    const { browser, admin, human, service, exp, send, jwt, wrongKeys, fetchKeys, origin } = await fixtures();
    let requests = 0;
    const assetPaths = [];
    const calls = [];
    const bindings = {
        ASSETS: {
            fetch(request) {
                ++requests;
                const path = new URL(request.url).pathname;
                assetPaths.push(path);
                if (path === "/off-origin") return Response.redirect("https://other.example.test/");
                if (path === "/userinfo") {
                    const location = new URL("/index.html", request.url);
                    location.username = "user";
                    return new Response(null, { status: 308, headers: { location: location.href } });
                }
                if (path === "/blob") {
                    const location = "blob:" + new URL(request.url).origin + "/index";
                    return new Response(null, { status: 308, headers: { location } });
                }
                if (path === "/on-origin") return new Response(null, { status: 308, headers: { location: "/index.html" } });
                if (path === "/service-worker.js") {
                    check(!request.headers.has("if-none-match"), "worker check must see the current asset");
                    return new Response("fallback", { headers: { "content-type": "text/html" } });
                }
                check([...request.headers.keys()].join() === "if-none-match", "only enrolled asset headers");
                // The binding's single-page-application fallback for a client route.
                if (path.startsWith("/s/")) return new Response("<!doctype html>app", { headers: { "content-type": "text/html" } });
                return new Response(request.method === "GET" ? "fixture" : null, {
                    headers: {
                        "set-cookie": "fixture=1", "access-control-allow-origin": "*",
                        "clear-site-data": "*", "x-test-extra": "drop", etag: '"fixture"',
                    },
                });
            },
        },
        HOME: {
            getByName(key) {
                check(key === "home", "fixed Home object");
                return {
                    openWire(identity) {
                        calls.push(["wire", identity]);
                        return { kind: "unsupported" };
                    },
                    async admin(identity, operation, body) {
                        calls.push(["admin", identity, operation, body && await new Response(body).text()]);
                        return { kind: "unsupported" };
                    },
                    gatewayStatus(identity, ...rest) {
                        calls.push(["gatewayStatus", identity, rest.length]);
                        return Response.json({ gateway: "reachable", accounts: [] }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    refreshGatewayStatus(identity, ...rest) {
                        calls.push(["refreshGatewayStatus", identity, rest.length]);
                        return Response.json({ gateway: "reachable", accounts: [], refreshed: true }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    gatewayAccounts(identity, ...rest) {
                        calls.push(["gatewayAccounts", identity, rest.length]);
                        return Response.json({ gateway: "reachable", accounts: [{ account: "claude/work" }] }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    gatewayAccount(identity, account, refresh, ...rest) {
                        calls.push(["gatewayAccount", identity, account, refresh, rest.length]);
                        return Response.json({ account: { account }, checked_at: 1 }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    browserSettings(identity, ...rest) {
                        calls.push(["browserSettings", identity, rest.length]);
                        return Response.json({ revision: "3", document: { principals: [email] } }, {
                            headers: { etag: '"3"', "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    async putBrowserSettings(identity, expectedRevision, body, ...rest) {
                        calls.push(["putBrowserSettings", identity, expectedRevision,
                            body && await new Response(body).text(), rest.length]);
                        return Response.json({ revision: "4", document: { principals: [email] } }, {
                            headers: { etag: '"4"', "set-cookie": "fixture=1" },
                        });
                    },
                    runnersStatus(identity, ...rest) {
                        calls.push(["runnersStatus", identity, rest.length]);
                        return Response.json({ checked_at: 1733500000000, runners: [
                            { name: "mac", runner_id: "machine", online: true, channels: 0 },
                        ] }, { headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" } });
                    },
                    async projects(identity, op, body, ...rest) {
                        calls.push(["projects", identity, op, body && await new Response(body).text(), rest.length]);
                        return Response.json({ kind: op.kind }, { headers: { "set-cookie": "fixture=1" } });
                    },
                    machines(identity, ...rest) {
                        calls.push(["machines", identity, rest.length]);
                        return Response.json({ checked_at: 1733500000000, machines: [{ name: "mac", online: true }] }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    machine(identity, runner, ...rest) {
                        calls.push(["machine", identity, runner, rest.length]);
                        return Response.json({ name: runner, online: true }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                    async runnerDirectories(identity, runner, body, ...rest) {
                        calls.push(["runnerDirectories", identity, runner, body && await new Response(body).text(),
                            rest.length]);
                        return Response.json({ runner, roots: ["/work"], entries: [], truncated: false }, {
                            headers: { "set-cookie": "fixture=1", "x-test-extra": "drop" },
                        });
                    },
                };
            },
        },
    };
    const route = (path, token, init) => send(path, token, init, bindings);
    async function expect(response, status, message) {
        const actual = await response;
        check(actual.status === status, message + ": expected " + status + ", got " + actual.status);
        if (status === 403) check(await actual.text() === "", message + ": refusal body");
        return actual;
    }

    const get = { headers: { "if-none-match": '"fixture"' } };
    const page = await expect(route("/", browser, get), 200, "valid string-audience JWT with spoofed headers");
    check(await page.text() === "fixture", "body from asset binding");
    const csp = page.headers.get("content-security-policy")?.split("; ");
    for (const rule of ["script-src 'self' 'wasm-unsafe-eval'", "connect-src 'self'", "require-trusted-types-for 'script'",
        "trusted-types svelte-trusted-html plak-service-worker", "frame-ancestors 'none'",
        "form-action 'none'", "object-src 'none'", "base-uri 'none'"]) {
        check(csp?.includes(rule), "enforced CSP: " + rule);
    }
    for (const [name, value] of Object.entries({
        "x-content-type-options": "nosniff", "x-frame-options": "DENY", "referrer-policy": "no-referrer",
        "cross-origin-resource-policy": "same-origin", "cross-origin-opener-policy": "same-origin",
        "cache-control": "private, no-store",
    })) check(page.headers.get(name) === value, "security header: " + name);
    check(page.headers.has("permissions-policy") && !page.headers.has("set-cookie")
        && !page.headers.has("access-control-allow-origin"), "no cookies or CORS");
    check(!page.headers.has("clear-site-data") && !page.headers.has("x-test-extra")
        && page.headers.get("etag") === '"fixture"', "asset response header allowlist");
    const arrayBrowser = await jwt({ ...human, aud: [human.aud], iat: exp - 580, nbf: exp - 580 });
    const head = await expect(route("/", arrayBrowser, { ...get, method: "HEAD" }), 200, "array audience with time leeway");
    check(await head.text() === "", "HEAD has no body");
    const tokens = [
        ["expired", jwt({ ...human, iat: exp - 700, exp: exp - 601 })],
        ["wrong audience", jwt({ ...human, aud: ["unrelated"] })],
        ["string audience is not a substring", jwt({ ...human, aud: human.aud + "-other" })],
        ["wrong issuer", jwt({ ...human, iss: "https://other.cloudflareaccess.com" })],
        ["wrong signature", jwt(human, {}, wrongKeys.privateKey)],
        ["wrong algorithm", jwt(human, { alg: "HS256" })],
        ["none algorithm", (await jwt(human, { alg: "none" })).replace(/[^.]+$/, "")],
        ["ES256 with RSA kid", jwt(human, { alg: "ES256" })],
        ["missing kid", jwt(human, { kid: undefined })],
        ["unsupported critical header", jwt(human, { crit: ["fixture"] })],
        ["unknown signing key", jwt(human, { kid: "unknown" })],
        ["future iat", jwt({ ...human, iat: exp - 500 })],
        ["future nbf", jwt({ ...human, nbf: exp - 100 })],
        ["missing JWT despite spoof", null],
        ["admin token on browser route", admin],
        ["wrong Origin", browser, { headers: { origin: "https://other.example.test" } }],
        ["service with browser audience", jwt({ ...service, aud: human.aud })],
        ["both audiences", jwt({ ...human, aud: [human.aud, service.aud] })],
        ["both audiences in one string", jwt({ ...human, aud: human.aud + "," + service.aud })],
    ];
    for (const [label, token, init] of tokens) await expect(route("/", await token, init ?? get), 403, label);
    await expect(route("/", browser, { method: "POST" }), 405, "no browser POST");
    await expect(route("/", browser, { method: "OPTIONS" }), 405, "no CORS preflight");
    check(requests === 2, "refused requests never reached assets");
    await expect(route("http://host.example.test/", browser, get), 403, "HTTP");
    await expect(route("https://other.example.test/", browser, get), 403, "request URL authority mismatch");
    await expect(route("/", browser, { headers: { ...get.headers, host: "other.example.test" } }), 403, "Host mismatch");
    await expect(send("/", browser, get, bindings, () => new Response(null, { status: 503 })), 503, "JWKS HTTP failure");
    await expect(send("/", browser, get, bindings, () => { throw new Error("fixture"); }), 503, "JWKS network failure");
    await expect(send("/", browser, get, bindings, () => Response.json({})), 503, "JWKS malformed response");
    let certReads = 0;
    const counted = (url, init) => (++certReads, fetchKeys(url, init));
    await expect(send("/", browser, get, bindings, counted), 200, "first verification");
    await expect(send("/", browser, get, bindings, counted), 200, "warm verification");
    await expect(send("/", await jwt(human, {}, wrongKeys.privateKey), get, bindings, counted), 403, "cached key still verifies");
    check(certReads === 1, "a warm isolate reuses the imported signing key");
    const offOrigin = await expect(route("/off-origin", browser, get), 404, "off-origin redirect");
    check(!offOrigin.headers.has("location"), "redirect target is not exposed");
    for (const path of ["/userinfo", "/blob"]) {
        const refused = await expect(route(path, browser, get), 404, "unsafe same-origin redirect " + path);
        check(!refused.headers.has("location"), "unsafe redirect target is not exposed " + path);
    }
    const onOrigin = await expect(route("/on-origin", browser, get), 308, "same-origin redirect");
    check(onOrigin.headers.get("location") === origin + "/index.html", "safe redirect retains location");
    // A reload of a client route reaches the assets fallback only after Access.
    const session = "/s/" + crypto.randomUUID();
    const served = requests;
    await expect(route(session, null, get), 403, "client route without JWT");
    check(requests === served, "a refused client route never reached assets");
    const app = await expect(route(session, browser, get), 200, "client route reload");
    check(assetPaths.at(-1) === session && await app.text() === "<!doctype html>app"
        && app.headers.get("content-security-policy") !== null, "client route gets the secured app shell");
    for (const path of ["/sw.js", "/service-worker.js"]) {
        const killed = await expect(route(path, browser, { headers: { ...get.headers, "service-worker": "script" } }),
            200, "worker kill switch: " + path);
        check(killed.headers.get("clear-site-data") === '"cache", "storage"'
            && (await killed.text()).includes("registration.unregister()"), "native kill-switch behavior");
    }
    const active = await expect(send("/service-worker.js", browser, { headers: { "service-worker": "script" } }, {
        ASSETS: { fetch: () => new Response("worker", { headers: { "content-type": "text/javascript" } }) },
    }), 200, "canonical worker is served");
    check(!active.headers.has("clear-site-data") && await active.text() === "worker", "real worker is not disabled");

    const wire = origin => ({ headers: { upgrade: "websocket", ...(origin && { origin }) } });
    await expect(route("/wire", browser, wire("https://other.example.test")), 403, "upgrade from wrong Origin");
    await expect(route("/wire", browser, wire()), 403, "upgrade without Origin");
    await expect(route("/wire", browser), 403, "wire without upgrade");
    await expect(route("/wire", admin, wire(origin)), 403, "admin token on wire");
    await expect(route("/wire/00000000-0000-0000-0000-000000000001", browser, wire(origin)), 403, "no public redemption");
    check(calls.length === 0, "refusals never reached Home");
    await expect(route("/wire", browser, wire(origin)), 501, "verified upgrade reached Home");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["wire", { principal: email, exp }]), "only signed wire identity");

    // Gateway status: a browser principal reaches Home with its verified identity only.
    const status = "/api/gateway/status";
    await expect(route(status, null), 403, "gateway status without JWT");
    await expect(route(status, admin), 403, "admin token on gateway status");
    await expect(route(status, browser, { headers: { origin: "https://other.example.test" } }), 403,
        "gateway status from wrong Origin");
    await expect(route(status + "?refresh=1", browser), 403, "gateway status rejects query");
    await expect(route(status, browser, { method: "PUT" }), 405, "gateway status rejects PUT");
    await expect(route(status, browser, { method: "POST" }), 403, "gateway status POST requires Origin");
    await expect(route(status, browser, { method: "POST", headers: { origin: "https://other.example.test" } }), 403,
        "gateway status POST rejects wrong Origin");
    await expect(route(status + "?refresh=1", browser, { method: "POST", headers: { origin } }), 403,
        "gateway status POST rejects query");
    check(calls.length === 0, "refused gateway status never reached Home");
    const assetCount = requests;
    const report = await expect(route(status, browser), 200, "authenticated gateway status");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["gatewayStatus", { principal: email, exp }, 0]),
        "only the signed identity reaches gateway status");
    const refreshed = await expect(route(status, browser, { method: "POST", headers: { origin } }), 200,
        "authenticated gateway status refresh POST");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["refreshGatewayStatus", { principal: email, exp }, 0])
        && (await refreshed.json()).refreshed === true
        && !refreshed.headers.has("set-cookie") && !refreshed.headers.has("x-test-extra"),
    "same-origin POST reaches refreshGatewayStatus with secured headers");
    check(requests === assetCount, "gateway status never falls back to assets");
    check((await report.json()).gateway === "reachable" && report.headers.get("content-type") === "application/json"
        && report.headers.get("cache-control") === "private, no-store" && !report.headers.has("set-cookie")
        && !report.headers.has("x-test-extra"), "secured JSON status");
    const statusHead = await expect(route(status, browser, { method: "HEAD" }), 200, "gateway status HEAD");
    check(await statusHead.text() === "" && calls.shift()[0] === "gatewayStatus", "HEAD has no body");
    const degraded = await expect(send(status, browser, {}, {
        HOME: { getByName: () => ({ gatewayStatus: () => Response.json({ gateway: "unreachable" }, { status: 503 }) }) },
    }), 503, "degraded gateway status");
    check((await degraded.json()).gateway === "unreachable", "degraded status body is kept");
    await expect(send(status, browser, {}, {
        HOME: { getByName: () => ({ gatewayStatus: () => ({ kind: "refused" }) }) },
    }), 403, "principal outside the Home allowlist");
    await expect(send(status, browser, {}, {
        HOME: { getByName: () => ({ gatewayStatus: () => new Response("leak", { status: 500 }) }) },
    }), 503, "Home failure body is not relayed");
    await expect(send(status, browser, {}, {
        HOME: { getByName: () => ({ gatewayStatus: () => { throw new Error("fixture"); } }) },
    }), 503, "gateway status RPC failure");

    // The fast account list: read-only, no query, the signed identity only.
    const accounts = "/api/gateway/accounts";
    await expect(route(accounts, null), 403, "account list without JWT");
    await expect(route(accounts, admin), 403, "admin token on the account list");
    await expect(route(accounts, browser, { headers: { origin: "https://other.example.test" } }), 403,
        "account list from wrong Origin");
    await expect(route(accounts + "?fast=1", browser), 403, "account list rejects query");
    const listPost = await expect(route(accounts, browser, { method: "POST", headers: { origin } }), 405,
        "account list is read-only");
    check(listPost.headers.get("allow") === "GET, HEAD", "account list Allow header");
    check(calls.length === 0, "refused account list never reached Home");
    const listed = await expect(route(accounts, browser), 200, "authenticated account list");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["gatewayAccounts", { principal: email, exp }, 0]),
        "only the signed identity reaches the account list");
    check((await listed.json()).accounts[0].account === "claude/work"
        && listed.headers.get("content-type") === "application/json"
        && listed.headers.get("cache-control") === "private, no-store" && !listed.headers.has("set-cookie")
        && !listed.headers.has("x-test-extra"), "secured JSON account list");
    const listHead = await expect(route(accounts, browser, { method: "HEAD" }), 200, "account list HEAD");
    check(await listHead.text() === "" && calls.shift()[0] === "gatewayAccounts", "account list HEAD has no body");
    const listDown = await expect(send(accounts, browser, {}, {
        HOME: { getByName: () => ({ gatewayAccounts: () => Response.json({ gateway: "unreachable" }, { status: 503 }) }) },
    }), 503, "degraded account list");
    check((await listDown.json()).gateway === "unreachable", "degraded account list body is kept");

    // One account: the path names it in the gateway's grammar; POST is its refresh.
    const account = "/api/gateway/account/";
    await expect(route(account + "claude", null), 403, "account without JWT");
    await expect(route(account + "claude", admin), 403, "admin token on an account");
    await expect(route(account + "claude?refresh=1", browser), 403, "account rejects query");
    await expect(route(account + "claude", browser, { method: "POST" }), 403, "account refresh requires Origin");
    await expect(route(account + "claude", browser, { method: "POST", headers: { origin: "https://other.example.test" } }),
        403, "account refresh rejects wrong Origin");
    await expect(route(account + "claude/work?x=1", browser, { method: "POST", headers: { origin } }), 403,
        "account refresh rejects query");
    const accountPut = await expect(route(account + "claude", browser, { method: "PUT", headers: { origin } }), 405,
        "account rejects PUT");
    check(accountPut.headers.get("allow") === "GET, HEAD, POST", "account Allow header");
    const accountAssets = requests;
    for (const invalid of ["", "Claude", "1claude", "claude/", "claude/Work", "claude/1work", "claude/work/x",
        "claude%2Fwork", "claude/..", "a".repeat(33), "claude/" + "a".repeat(33), "claude/work/", "cl aude"]) {
        const missing = await expect(route(account + invalid, browser), 404, "invalid account path: " + invalid);
        check(await missing.text() === "", "an invalid account has no body: " + invalid);
        const refused = await expect(route(account + invalid, browser, { method: "POST", headers: { origin } }), 405,
            "invalid account refresh: " + invalid);
        check(refused.headers.get("allow") === "GET, HEAD", "an invalid account takes no write: " + invalid);
    }
    check(calls.length === 0 && requests === accountAssets, "an invalid account reaches neither Home nor assets");
    for (const name of ["claude", "claude/work", "a", "a".repeat(32) + "/" + "b".repeat(32), "open-router/k-2"]) {
        const read = await expect(route(account + name, browser), 200, "account read: " + name);
        check(JSON.stringify(calls.shift()) === JSON.stringify(["gatewayAccount", { principal: email, exp }, name, false, 0]),
            "a read names the account and never refreshes: " + name);
        check((await read.json()).account.account === name && read.headers.get("content-type") === "application/json"
            && read.headers.get("cache-control") === "private, no-store" && !read.headers.has("set-cookie")
            && !read.headers.has("x-test-extra"), "secured JSON account: " + name);
        const renewed = await expect(route(account + name, browser, { method: "POST", headers: { origin } }), 200,
            "account refresh: " + name);
        check(JSON.stringify(calls.shift()) === JSON.stringify(["gatewayAccount", { principal: email, exp }, name, true, 0])
            && (await renewed.json()).account.account === name, "a same-origin POST refreshes only that account: " + name);
    }
    const accountHead = await expect(route(account + "claude", browser, { method: "HEAD" }), 200, "account HEAD");
    check(await accountHead.text() === "" && calls.shift()[3] === false, "account HEAD has no body and no refresh");
    const accountHome = reply => ({ HOME: { getByName: () => ({ gatewayAccount: reply }) } });
    for (const [label, reply, code, body] of [
        ["unknown account", () => Response.json({ error: "unknown_account" }, { status: 404 }), 404, "unknown_account"],
        ["degraded account", () => Response.json({ gateway: "unreachable" }, { status: 503 }), 503, "unreachable"],
        ["principal outside the Home allowlist", () => ({ kind: "refused" }), 403, ""],
        ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503, ""],
        ["unexpected Home status", () => new Response("leak", { status: 400 }), 503, ""],
        ["account RPC failure", () => { throw new Error("fixture"); }, 503, ""],
    ]) {
        for (const init of [{}, { method: "POST", headers: { origin } }]) {
            const answered = await expect(send(account + "claude", browser, init, accountHome(reply)), code,
                label + " (" + (init.method ?? "GET") + ")");
            const text = await answered.text();
            check(body ? text.includes(body) : text === "", label + ": body", text);
        }
    }
    check(requests === accountAssets && calls.length === 0, "accounts never fall back to assets");

    // Browser settings: Access, the Home allowlist, same-Origin writes and a strong CAS tag.
    const settingsPath = "/api/settings";
    const settingsBody = JSON.stringify({ principals: [email] });
    const settingsPut = (headers, token = browser, path = settingsPath) =>
        route(path, token, { method: "PUT", body: settingsBody, headers });
    const cas = { origin, "if-match": '"3"' };
    await expect(route(settingsPath, null), 403, "settings without JWT");
    await expect(route(settingsPath, admin), 403, "admin token on browser settings");
    await expect(route(settingsPath, browser, { headers: { origin: "https://other.example.test" } }), 403,
        "settings read from wrong Origin");
    await expect(route(settingsPath + "?revision=3", browser), 403, "settings query");
    await expect(route(settingsPath, browser, { headers: { upgrade: "websocket", origin } }), 403, "settings upgrade");
    await expect(settingsPut({ "if-match": '"3"' }), 403, "settings write without Origin");
    await expect(settingsPut({ ...cas, origin: "https://other.example.test" }), 403, "settings write from wrong Origin");
    await expect(settingsPut(cas, null), 403, "settings write without JWT");
    await expect(settingsPut({ origin }, null), 403, "Access is checked before CAS");
    await expect(settingsPut(cas, admin), 403, "admin token on browser settings write");
    await expect(settingsPut(cas, browser, settingsPath + "?x=1"), 403, "settings write query");
    await expect(settingsPut({ origin }), 428, "settings write requires CAS");
    await expect(settingsPut({ origin, "if-match": "*" }), 428, "no wildcard settings CAS");
    await expect(settingsPut({ origin, "if-match": 'W/"3"' }), 428, "no weak settings CAS");
    await expect(settingsPut({ origin, "if-match": "3" }), 428, "unquoted settings CAS");
    await expect(settingsPut({ origin, "if-match": '"03"' }), 428, "non-canonical settings CAS");
    const settingsPost = await expect(route(settingsPath, browser, { method: "POST", body: "{}", headers: { origin } }),
        405, "settings POST");
    check(settingsPost.headers.get("allow") === "GET, HEAD, PUT", "settings Allow header");
    await expect(route(settingsPath, browser, { method: "DELETE", headers: { origin } }), 405, "settings DELETE");
    for (const [path, allow] of [
        ["/", "GET, HEAD"],
        [status, "GET, HEAD, POST"],
        ["/api/gateway/accounts", "GET, HEAD"],
        ["/api/gateway/account/claude/work", "GET, HEAD, POST"],
        ["/api/runners/status", "GET, HEAD"],
        ["/api/settings/", "GET, HEAD"],
        ["/api/settings/x", "GET, HEAD"],
    ]) {
        const refused = await expect(settingsPut(cas, browser, path), 405, "PUT is only for settings: " + path);
        check(refused.headers.get("allow") === allow, "expected Allow header on " + path);
    }
    check(calls.length === 0, "refused settings requests never reached Home");
    const settingsAssets = requests;
    const document = await expect(route(settingsPath, browser), 200, "authenticated settings read");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["browserSettings", { principal: email, exp }, 0]),
        "only the signed identity reaches the settings read");
    check(JSON.stringify(await document.json()) === JSON.stringify({ revision: "3", document: { principals: [email] } })
        && document.headers.get("etag") === '"3"' && document.headers.get("content-type") === "application/json"
        && document.headers.get("cache-control") === "private, no-store" && !document.headers.has("set-cookie")
        && !document.headers.has("x-test-extra") && document.headers.has("content-security-policy"),
        "secured settings JSON with its CAS tag");
    const documentHead = await expect(route(settingsPath, browser, { method: "HEAD" }), 200, "settings HEAD");
    check(await documentHead.text() === "" && documentHead.headers.get("etag") === '"3"'
        && calls.shift()[0] === "browserSettings", "settings HEAD keeps the tag and has no body");
    const wide = "18446744073709551615";
    const saved = await expect(settingsPut({ origin, "if-match": '"' + wide + '"' }), 200, "settings write");
    check(JSON.stringify(calls.shift()) === JSON.stringify(
        ["putBrowserSettings", { principal: email, exp }, wide, settingsBody, 0]), "typed settings CAS write");
    check((await saved.json()).revision === "4" && saved.headers.get("etag") === '"4"'
        && saved.headers.get("cache-control") === "private, no-store" && !saved.headers.has("set-cookie"),
        "settings write answers the saved revision");
    check(requests === settingsAssets && calls.length === 0, "settings never fall back to assets");
    const settingsHome = reply => ({ HOME: { getByName: () => ({ browserSettings: reply, putBrowserSettings: reply }) } });
    for (const [label, reply, code] of [
        ["principal outside the Home allowlist", () => ({ kind: "refused" }), 403],
        ["Home retry later", () => ({ kind: "retry_later" }), 503],
        ["stale settings CAS", () => new Response(null, { status: 412 }), 412],
        ["invalid or principal-changing settings", () => new Response("detail", { status: 400 }), 400],
        ["Home CAS refusal", () => new Response(null, { status: 428 }), 428],
        ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503],
        ["settings RPC failure", () => { throw new Error("fixture"); }, 503],
    ]) {
        for (const init of [{}, { method: "PUT", body: settingsBody, headers: cas }]) {
            const refused = await expect(send(settingsPath, browser, init, settingsHome(reply)), code,
                label + " (" + (init.method ?? "GET") + ")");
            // Only a refused write's 400 relays its reason.
            const body = code === 400 && init.method === "PUT" ? "detail" : "";
            if (code !== 200) check(await refused.text() === body, label + ": relayed body", body);
        }
    }
    const untagged = await expect(send(settingsPath, browser, {}, settingsHome(() => Response.json({}, {
        headers: { etag: 'W/"bad"' } }))), 200, "a malformed Home tag");
    check(!untagged.headers.has("etag"), "only a strong revision tag is relayed");

    // Runner presence: read-only, browser Access and the Home allowlist.
    const runners = "/api/runners/status";
    await expect(route(runners, null), 403, "runner status without JWT");
    await expect(route(runners, admin), 403, "admin token on runner status");
    await expect(route(runners, browser, { headers: { origin: "https://other.example.test" } }), 403,
        "runner status from wrong Origin");
    await expect(route(runners + "?name=mac", browser), 403, "runner status query");
    await expect(route(runners, browser, { headers: { upgrade: "websocket", origin } }), 403, "runner status upgrade");
    await expect(route(runners, browser, { method: "POST", headers: { origin } }), 405, "runner status is read-only");
    check(calls.length === 0, "refused runner status never reached Home");
    const presence = await expect(route(runners, browser), 200, "authenticated runner status");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["runnersStatus", { principal: email, exp }, 0]),
        "only the signed identity reaches runner status");
    check(JSON.stringify(await presence.json()) === JSON.stringify({ checked_at: 1733500000000, runners: [
        { name: "mac", runner_id: "machine", online: true, channels: 0 }] })
        && presence.headers.get("content-type") === "application/json"
        && presence.headers.get("cache-control") === "private, no-store" && !presence.headers.has("set-cookie")
        && !presence.headers.has("x-test-extra"), "secured runner status JSON");
    const presenceHead = await expect(route(runners, browser, { method: "HEAD" }), 200, "runner status HEAD");
    check(await presenceHead.text() === "" && calls.shift()[0] === "runnersStatus", "runner status HEAD has no body");
    for (const [label, reply, code] of [
        ["principal outside the Home allowlist", () => ({ kind: "refused" }), 403],
        ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503],
        ["unexpected Home status", () => new Response("leak", { status: 404 }), 503],
        ["runner status RPC failure", () => { throw new Error("fixture"); }, 503],
    ]) {
        const refused = await expect(send(runners, browser, {}, { HOME: { getByName: () => ({ runnersStatus: reply }) } }),
            code, label);
        check(await refused.text() === "", label + ": no relayed body");
    }
    check(requests === settingsAssets && calls.length === 0, "runner status never falls back to assets");

    // Machine readings: every machine, or one by name; read-only like the presence above.
    const everyMachine = { checked_at: 1733500000000, machines: [{ name: "mac", online: true }] };
    for (const [path, rpc, answer] of [
        ["/api/machines", ["machines", { principal: email, exp }, 0], everyMachine],
        ["/api/machines/mac", ["machine", { principal: email, exp }, "mac", 0], { name: "mac", online: true }],
    ]) {
        await expect(route(path, null), 403, path + " without JWT");
        await expect(route(path, admin), 403, "admin token on " + path);
        await expect(route(path, browser, { headers: { origin: "https://other.example.test" } }), 403,
            path + " from wrong Origin");
        await expect(route(path + "?live=1", browser), 403, path + " rejects query");
        const write = await expect(route(path, browser, { method: "POST", headers: { origin } }), 405,
            path + " is read-only");
        check(write.headers.get("allow") === "GET, HEAD", path + " Allow header");
        check(calls.length === 0, "a refused request never reached Home: " + path);
        const read = await expect(route(path, browser), 200, "authenticated " + path);
        check(JSON.stringify(calls.shift()) === JSON.stringify(rpc), "the signed identity and the name reach Home: " + path);
        check(JSON.stringify(await read.json()) === JSON.stringify(answer)
            && read.headers.get("content-type") === "application/json"
            && read.headers.get("cache-control") === "private, no-store" && !read.headers.has("set-cookie")
            && !read.headers.has("x-test-extra"), "secured JSON: " + path);
        const readHead = await expect(route(path, browser, { method: "HEAD" }), 200, path + " HEAD");
        check(await readHead.text() === "" && calls.shift()[0] === rpc[0], path + " HEAD has no body");
        for (const [label, reply, code] of [
            ["unknown machine", () => new Response(null, { status: 404 }), rpc[0] === "machine" ? 404 : 503],
            ["principal outside the Home allowlist", () => ({ kind: "refused" }), 403],
            ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503],
            ["machine RPC failure", () => { throw new Error("fixture"); }, 503],
        ]) {
            const refused = await expect(send(path, browser, {}, { HOME: { getByName: () => ({ [rpc[0]]: reply }) } }),
                code, label + ": " + path);
            check(await refused.text() === "", label + ": no relayed body: " + path);
        }
    }
    for (const invalid of ["Mac", "1mac", "", "mac/x", "mac%2Fx", "a".repeat(33)]) {
        await expect(route("/api/machines/" + invalid, browser), 404, "no machine at " + invalid);
    }
    check(requests === settingsAssets && calls.length === 0, "machine readings never fall back to assets");

    // The workspace picker's listing: a same-Origin POST and nothing else.
    const dirs = "/api/runners/mac/dirs";
    const query = JSON.stringify({ query: "plak", prefix: "/work/dev" });
    const list = (headers, token = browser, path = dirs, body = query) =>
        route(path, token, { method: "POST", body, headers });
    await expect(list({ origin }, null), 403, "directory listing without JWT");
    await expect(list({ origin }, admin), 403, "admin token on a directory listing");
    await expect(list({}), 403, "directory listing without Origin");
    await expect(list({ origin: "https://other.example.test" }), 403, "directory listing from wrong Origin");
    await expect(list({ origin }, browser, dirs + "?query=plak"), 403, "directory listing rejects query");
    await expect(list({ origin, upgrade: "websocket" }), 403, "directory listing upgrade");
    for (const method of ["GET", "HEAD", "PUT", "DELETE"]) {
        const refused = await expect(route(dirs, browser, { method, headers: { origin } }), 405,
            "directory listing is POST only: " + method);
        check(refused.headers.get("allow") === "POST", "directory listing Allow header: " + method);
    }
    // Outside the runner-name grammar the path is no listing: a write is refused.
    for (const invalid of ["/api/runners/Mac/dirs", "/api/runners/1mac/dirs", "/api/runners//dirs",
        "/api/runners/mac/dirs/", "/api/runners/mac/dirs/x", "/api/runners/" + "a".repeat(33) + "/dirs",
        "/api/runners/mac%2Fx/dirs", "/api/runners/status"]) {
        const refused = await expect(list({ origin }, browser, invalid), 405, "no listing at " + invalid);
        check(refused.headers.get("allow") === "GET, HEAD", "no write at " + invalid);
    }
    check(calls.length === 0 && requests === settingsAssets, "a refused listing reaches neither Home nor assets");
    for (const name of ["mac", "a", "build-2", "a".repeat(32)]) {
        const listed = await expect(list({ origin }, browser, "/api/runners/" + name + "/dirs"), 200,
            "directory listing: " + name);
        check(JSON.stringify(calls.shift()) === JSON.stringify(
            ["runnerDirectories", { principal: email, exp }, name, query, 0]),
        "the signed identity, the runner and the body reach Home: " + name);
        check(JSON.stringify(await listed.json()) === JSON.stringify(
            { runner: name, roots: ["/work"], entries: [], truncated: false })
            && listed.headers.get("content-type") === "application/json"
            && listed.headers.get("cache-control") === "private, no-store" && !listed.headers.has("set-cookie")
            && !listed.headers.has("x-test-extra"), "secured JSON listing: " + name);
    }
    const dirsHome = reply => ({ HOME: { getByName: () => ({ runnerDirectories: reply }) } });
    for (const [label, reply, code] of [
        ["unpaired runner", () => new Response("detail", { status: 404 }), 404],
        ["listing body outside its bounds", () => new Response("detail", { status: 400 }), 400],
        ["principal outside the Home allowlist", () => ({ kind: "refused" }), 403],
        ["Home retry later", () => ({ kind: "retry_later" }), 503],
        ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503],
        ["unexpected Home status", () => new Response("leak", { status: 501 }), 503],
        ["listing RPC failure", () => { throw new Error("fixture"); }, 503],
    ]) {
        const refused = await expect(send(dirs, browser, { method: "POST", body: query, headers: { origin } },
            dirsHome(reply)), code, label);
        check(await refused.text() === "", label + ": no relayed body");
    }
    check(requests === settingsAssets && calls.length === 0, "a listing never falls back to assets");

    // Every project operation reaches Home as the kind the policy decided.
    const project = "00000000-0000-4000-8000-0000000000a1";
    const projectPath = "/api/projects/" + project;
    const match = { origin, "if-match": '"3"' };
    for (const [method, path, headers, op, sends] of [
        ["GET", "/api/projects", {}, { kind: "listProjects" }],
        ["PUT", projectPath, match, { kind: "putProject", project, expectedRevision: "3" }, "{}"],
        ["DELETE", projectPath, match, { kind: "deleteProject", project, expectedRevision: "3" }],
        ["GET", "/api/runners/mac/clones", {}, { kind: "runnerClones", runner: "mac" }],
        ["POST", "/api/runners/mac/folder", { origin }, { kind: "runnerFolder", runner: "mac" }, "{}"],
        ["GET", "/api/runners/mac/repositories", {}, { kind: "runnerRepositories", runner: "mac" }],
    ]) {
        const reply = await expect(route(path, browser, { method, headers, body: sends }), 200, op.kind);
        check(JSON.stringify(calls.shift()) === JSON.stringify(
            ["projects", { principal: email, exp }, op, sends ?? null, 0]), "Home is asked for " + op.kind);
        check((await reply.json()).kind === op.kind && !reply.headers.has("set-cookie"), "secured JSON: " + op.kind);
    }
    await expect(route(projectPath, browser, { method: "DELETE", headers: { "if-match": '"3"' } }), 403,
        "deleting a project needs Origin");
    await expect(route(projectPath, browser, { method: "PUT", body: "{}", headers: { origin } }), 428,
        "a project write needs If-Match");
    check(calls.length === 0, "a refused project write does not reach Home");
    const refusal = { error: "folder_taken", message: "taken" };
    for (const [label, reply, code, body] of [
        ["refused save", () => Response.json(refusal, { status: 409 }), 409, refusal],
        ["refused draft", () => Response.json(refusal, { status: 400 }), 400, refusal],
        ["refused folder", () => Response.json(refusal, { status: 422 }), 422, refusal],
        ["malformed read", () => new Response(null, { status: 400 }), 400],
        ["deleted", () => new Response(null, { status: 204 }), 204],
        ["unknown project", () => new Response(null, { status: 404 }), 404],
        ["stale project", () => new Response(null, { status: 412 }), 412],
        ["Home retry later", () => ({ kind: "retry_later" }), 503],
        ["Home failure body is not relayed", () => new Response("leak", { status: 500 }), 503],
    ]) {
        const answered = await expect(send(projectPath, browser, { method: "PUT", body: "{}", headers: match },
            { HOME: { getByName: () => ({ projects: reply }) } }), code, label);
        check(await answered.text() === (body ? JSON.stringify(body) : ""), label + ": body");
        check(answered.headers.has("content-type") === !!body, label + ": only a body has a type");
    }

    await expect(route("/admin/settings", browser), 403, "browser token on admin route");
    await expect(route("/admin/settings", await jwt({ ...service, aud: [service.aud, human.aud] })), 403, "admin both audiences");
    await expect(route("/admin/settings", await jwt({ ...service, aud: service.aud + "," + human.aud })), 403, "admin combined string");
    await expect(route("/admin/settings", await jwt({ ...human, aud: service.aud })), 403, "human with admin audience");
    await expect(route("/admin/settings", await jwt({ ...service, common_name: "unrelated.access" })), 403, "not the owner");
    await expect(route("/admin/settings", admin, { method: "POST" }), 405, "unsupported admin method");
    await expect(route("/admin/settings", admin, { method: "PUT" }), 428, "settings PUT requires CAS");
    await expect(route("/admin/settings", admin, { method: "PUT", headers: { "if-match": "*" } }), 428, "no wildcard CAS");
    await expect(route("/admin/settings", admin, { method: "PUT", headers: { "if-match": 'W/"7"' } }), 428, "no weak CAS");
    await expect(route("/admin/settings", admin, { headers: { origin } }), 403, "no admin Origin header");
    await expect(route("/admin/settings?query=1", admin), 403, "no admin query");
    await expect(route("/admin/settings", admin, { headers: { upgrade: "websocket" } }), 403, "no admin upgrade");
    check(calls.length === 0, "invalid admin requests never reached Home");
    const revision = "18446744073709551615";
    for (const [path, method, operation] of [
        ["/admin/settings", "GET", { kind: "getSettings" }],
        ["/admin/settings", "PUT", { kind: "putSettings", expectedRevision: revision }],
        ["/admin/gateway/status", "GET", { kind: "gatewayStatus" }],
        ["/admin/gateway/status", "POST", { kind: "refreshGatewayStatus" }],
        ["/admin/runners/local-runner/pair", "POST", { kind: "pair", runner: "local-runner" }],
        ["/admin/runners/local-runner/unpair", "POST", { kind: "unpair", runner: "local-runner" }],
        ["/admin/runners/local-runner/unpair", "DELETE", { kind: "unpair", runner: "local-runner" }],
        ["/admin/diagnostics", "GET", { kind: "diagnostics" }],
        ["/admin/sessions/9f2c-a.b_c/export", "GET", { kind: "exportSession", session: "9f2c-a.b_c" }],
        ["/admin/import", "POST", { kind: "importSession" }],
        ["/admin/import/adopt", "POST", { kind: "importSession", adopt: true }],
    ]) {
        const body = method === "GET" ? null : "{}";
        await expect(route(path, admin, { method, body, headers: { "if-match": '"' + revision + '"' } }), 501, method + " " + path);
        check(JSON.stringify(calls.shift()) === JSON.stringify(
            ["admin", { principal: env.ACCESS_ADMIN_CLIENT_ID, exp }, operation, body],
        ), "typed admin call with no request headers: " + path);
    }
    const unpairGet = await expect(route("/admin/runners/local-runner/unpair", admin), 405, "unpair method");
    check(unpairGet.headers.get("allow") === "POST, DELETE", "unpair allows POST and DELETE");
    await expect(route("/admin/runners/local-runner/pair", admin, { method: "DELETE" }), 405, "pair is POST only");
    for (const [path, method, allow] of [
        ["/admin/import", "GET", "POST"],
        ["/admin/import/adopt", "GET", "POST"],
        ["/admin/diagnostics", "POST", "GET"],
        ["/admin/sessions/9f2c/export", "POST", "GET"],
    ]) {
        const refused = await expect(route(path, admin, { method, body: method === "GET" ? null : "{}" }), 405,
            method + " " + path);
        check(refused.headers.get("allow") === allow, path + " allows " + allow);
    }
    for (const path of ["/admin/sessions/../export", "/admin/sessions/-x/export", "/admin/sessions/x/import",
        "/admin/sessions/" + "x".repeat(129) + "/export"]) {
        await expect(route(path, admin), 403, "unrouted " + path);
    }
    check(calls.length === 0, "unrouted admin requests never reached Home");
    await expect(send("/admin/settings", admin, {}, {
        HOME: { getByName: () => ({ admin: () => ({ kind: "retry_later" }) }) },
    }), 503, "Home retry later");
    await expect(send("/wire", browser, wire(origin), {
        HOME: { getByName: () => ({ openWire: () => { throw new Error("fixture"); } }) },
    }), 503, "Home RPC failure");
    await testLocalIngress(browser);
}

// The local entry's authenticator admits loopback HTTP without Access only when
// its configuration is complete and unmixed; everything else stays fail-closed.
// The Worker's own entry, which passes no authenticator, never admits it.
async function testLocalIngress(accessToken) {
    const origin = "http://127.0.0.1:8788";
    const token = "local-owner-token-0123456789abcdefghij";
    const browserToken = "local-browser-token-0123456789abcdefgh";
    const local = {
        PLAK_LOCAL_MODE: "loopback", WEB_ORIGIN: origin, LOCAL_PRINCIPAL: "local@localhost",
        ACCESS_ADMIN_CLIENT_ID: "local-owner", LOCAL_ADMIN_TOKEN: token, LOCAL_BROWSER_TOKEN: browserToken,
    };
    const calls = [];
    const home = {
        getByName(key) {
            check(key === "home", "fixed Home object");
            return {
                async admin(identity, operation) {
                    calls.push(["admin", identity.principal, operation.kind]);
                    return Response.json(null, { headers: { etag: '"0"' } });
                },
                browserSettings(identity) {
                    calls.push(["browserSettings", identity.principal]);
                    return Response.json({ principals: [identity.principal] }, { headers: { etag: '"1"' } });
                },
            };
        },
    };
    const noKeys = () => { throw new Error("local mode never fetches Access keys"); };
    const send = (path, init = {}, bindings = {}, base = origin, auth = localAuth) => serveIngress(
        new Request(new URL(path, base), init), { ...local, HOME: home, ...bindings }, noKeys, auth);
    const expect = async (promise, code, message) => {
        const response = await promise;
        check(response.status === code, `${message}: expected ${code}, got ${response.status}`);
        return response;
    };
    const bearer = value => ({ headers: { authorization: "Bearer " + value } });
    const cookie = value => ({ headers: { cookie: "theme=dark; plak_local=" + value } });

    const assets = { ASSETS: { fetch: () => Response.redirect(origin + "/index.html", 308) } };
    const asset = await expect(send("/on-origin", cookie(browserToken), assets), 308, "local asset redirect");
    check(asset.headers.get("location") === origin + "/index.html", "local redirect retains location");

    const settings = await expect(send("/api/settings", bearer(browserToken)), 200, "local browser bearer");
    check((await settings.json()).principals[0] === "local@localhost", "local browser principal");
    await expect(send("/api/settings", cookie(browserToken)), 200, "local browser cookie");
    await expect(send("/admin/settings", bearer(token)), 200, "local owner settings");
    check(JSON.stringify(calls) === JSON.stringify([
        ["browserSettings", "local@localhost"], ["browserSettings", "local@localhost"],
        ["admin", "local-owner", "getSettings"],
    ]), "local identities reach Home");

    for (const [init, message] of [
        [{}, "no token"], [bearer(browserToken + "x"), "wrong token"], [bearer(token), "owner token"],
        [cookie(browserToken + "x"), "wrong cookie"],
        [{ headers: { cookie: `plak_local=${browserToken}; plak_local=${browserToken}` } }, "two cookies"],
        [{ headers: { authorization: "Bearer wrong", cookie: "plak_local=" + browserToken } },
            "a wrong bearer beside a good cookie"],
        [{ headers: { "cf-access-jwt-assertion": accessToken } }, "Access assertion"],
    ]) {
        await expect(send("/api/settings", init), 403, "local browser " + message);
        await expect(send("/wire", { headers: { upgrade: "websocket", origin, ...init.headers } }), 403,
            "local socket " + message);
    }
    for (const [init, message] of [
        [{}, "no token"], [bearer(token + "x"), "wrong token"], [bearer("short"), "short token"],
        [bearer(browserToken), "browser token"], [cookie(token), "owner token as a cookie"],
        [{ headers: { authorization: token } }, "token without scheme"],
        [{ headers: { "cf-access-jwt-assertion": accessToken } }, "Access assertion is not a local token"],
    ]) {
        await expect(send("/admin/settings", init), 403, "local admin " + message);
    }
    const signedIn = bearer(browserToken).headers;
    await expect(send("/admin/settings", { headers: { origin, ...bearer(token).headers } }), 403,
        "local admin from a browser origin");
    await expect(send("/api/settings", bearer(browserToken), {}, "http://localhost:8788"), 403,
        "other loopback spelling");
    await expect(send("/api/settings", { headers: { host: "attacker.example", ...signedIn } }), 403, "rebound host");
    await expect(send("/api/settings", { method: "PUT", body: "{}", headers: signedIn }), 403,
        "local write without Origin");
    await expect(send("/wire", { headers: { upgrade: "websocket", origin: "http://evil.example", ...signedIn } }),
        403, "local socket from another origin");

    // The one-click sign-in sets the browser token as a strict HttpOnly cookie
    // and drops it from the URL; anything else is refused or not a sign-in.
    const signIn = (path, init = {}, bindings = {}) => localSignIn(
        new Request(new URL(path, origin), init), { ...local, ...bindings });
    const redirect = await signIn("/?token=" + browserToken);
    check(redirect.status === 302 && redirect.headers.get("location") === "/", "sign-in redirects to /");
    check(redirect.headers.get("set-cookie")
        === `plak_local=${browserToken}; Path=/; Max-Age=604800; HttpOnly; SameSite=Strict`, "sign-in cookie");
    for (const [path, init, message] of [
        ["/?token=" + token, {}, "owner token"],
        ["/?token=" + browserToken + "x", {}, "wrong token"],
        ["/?token=", {}, "empty token"],
        [`/?token=${browserToken}&next=/admin`, {}, "extra parameter"],
        [`/?token=${browserToken}&token=${browserToken}`, {}, "repeated token"],
        ["/?token=" + browserToken, { method: "HEAD" }, "HEAD"],
        ["/?token=" + browserToken, { headers: { host: "attacker.example" } }, "rebound host"],
        ["/?token=" + browserToken, { headers: { origin: "http://evil.example" } }, "foreign origin"],
    ]) {
        const reply = await signIn(path, init);
        check(reply?.status === 403 && !reply.headers.has("set-cookie"), "sign-in refuses " + message);
    }
    check(await signIn("/s/session?token=" + browserToken) === null, "sign-in is only at /");
    check(await signIn("/") === null, "the app root without a token is not a sign-in");
    check(await signIn("/?token=" + browserToken, {}, { PLAK_LOCAL_MODE: undefined }) === null,
        "sign-in needs a complete local configuration");

    for (const [bindings, message] of [
        [{ PLAK_LOCAL_MODE: undefined }, "no mode"],
        [{ PLAK_LOCAL_MODE: "1" }, "unknown mode"],
        [{ PLAK_LOCAL_MODE: "" }, "empty mode"],
        [{ ACCESS_ISSUER: "https://test-team.cloudflareaccess.com" }, "mixed with Access issuer"],
        [{ ACCESS_BROWSER_AUD: "browser" }, "mixed with Access audience"],
        [{ ACCESS_ADMIN_AUD: "admin" }, "mixed with Access admin audience"],
        [{ ACCESS_BROWSER_SERVICE_CLIENT_ID: "svc" }, "mixed with Access service browser"],
        [{ WEB_ORIGIN: "https://host.example.test" }, "public origin"],
        [{ WEB_ORIGIN: "http://192.168.1.2:8788" }, "LAN origin"],
        [{ WEB_ORIGIN: "http://127.0.0.1" }, "origin without port"],
        [{ LOCAL_PRINCIPAL: undefined }, "no browser principal"],
        [{ LOCAL_PRINCIPAL: "local-owner" }, "browser principal is the owner"],
        [{ ACCESS_ADMIN_CLIENT_ID: undefined }, "no owner"],
        [{ LOCAL_ADMIN_TOKEN: undefined }, "no owner token"],
        [{ LOCAL_ADMIN_TOKEN: "too-short" }, "weak owner token"],
        [{ LOCAL_BROWSER_TOKEN: undefined }, "no browser token"],
        [{ LOCAL_BROWSER_TOKEN: "too-short" }, "weak browser token"],
        [{ LOCAL_BROWSER_TOKEN: token }, "browser token is the owner token"],
    ]) {
        const base = bindings.WEB_ORIGIN ?? origin;
        await expect(send("/api/settings", bearer(browserToken), bindings, base), 503, "local config " + message);
        await expect(send("/admin/settings", bearer(token), bindings, base), 503, "local admin config " + message);
    }

    // The Worker's entry passes no authenticator: a complete local
    // configuration alone is unconfigured, and with Access set up, plain
    // HTTP and the local tokens are refused.
    for (const [path, init] of [["/api/settings", bearer(browserToken)], ["/admin/settings", bearer(token)]]) {
        await expect(serveIngress(new Request(origin + path, init), { ...local, HOME: home }, noKeys), 503,
            "the Worker entry has no local mode: " + path);
    }
    const access = {
        PLAK_LOCAL_MODE: undefined, ACCESS_ISSUER: "https://test-team.cloudflareaccess.com",
        ACCESS_BROWSER_AUD: "browser", ACCESS_ADMIN_AUD: "admin",
    };
    const production = (path, init, bindings) => serveIngress(
        new Request(new URL(path, bindings.WEB_ORIGIN ?? origin), init), { ...local, HOME: home, ...bindings }, noKeys);
    await expect(production("/api/settings", bearer(browserToken), access), 403,
        "Access deployment refuses loopback HTTP");
    await expect(production("/admin/settings", bearer(token), { ...access, WEB_ORIGIN: "https://host.example.test" }),
        403, "Access deployment ignores the local owner token");
}
