import { serveIngress } from "../src/ingress.mjs";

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
    const human = { ...base, aud: [env.ACCESS_BROWSER_AUD], email, sub: "human" };
    const service = { ...base, aud: [env.ACCESS_ADMIN_AUD], common_name: env.ACCESS_ADMIN_CLIENT_ID, sub: "" };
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
    function send(path, token, init, bindings) {
        const headers = new Headers(spoof);
        if (token) headers.set("cf-access-jwt-assertion", token);
        for (const [name, value] of Object.entries(init?.headers ?? {})) headers.set(name, value);
        return serveIngress(new Request(env.WEB_ORIGIN + path, { ...init, headers }), { ...env, ...bindings }, fetchKeys);
    }
    return { browser, admin, human, service, exp, send, jwt, wrongKeys, origin: env.WEB_ORIGIN };
}

export async function testIngress() {
    const { browser, admin, human, service, exp, send, jwt, wrongKeys, origin } = await fixtures();
    let requests = 0;
    const calls = [];
    const bindings = {
        ASSETS: {
            fetch(request) {
                ++requests;
                check([...request.headers.keys()].join() === "if-none-match", "only enrolled asset headers");
                return new Response(request.method === "GET" ? "fixture" : null, {
                    headers: { "set-cookie": "fixture=1", "access-control-allow-origin": "*" },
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
    const page = await expect(route("/", browser, get), 200, "valid JWT with spoofed headers");
    check(await page.text() === "fixture", "body from asset binding");
    const csp = page.headers.get("content-security-policy")?.split("; ");
    for (const rule of ["script-src 'self'", "connect-src 'self'", "require-trusted-types-for 'script'",
        "frame-ancestors 'none'", "object-src 'none'", "base-uri 'none'"]) {
        check(csp?.includes(rule), "enforced CSP: " + rule);
    }
    for (const [name, value] of Object.entries({
        "x-content-type-options": "nosniff", "x-frame-options": "DENY", "referrer-policy": "no-referrer",
        "cross-origin-resource-policy": "same-origin", "cross-origin-opener-policy": "same-origin",
        "cache-control": "private, no-store",
    })) check(page.headers.get(name) === value, "security header: " + name);
    check(page.headers.has("permissions-policy") && !page.headers.has("set-cookie")
        && !page.headers.has("access-control-allow-origin"), "no cookies or CORS");
    const head = await expect(route("/", browser, { ...get, method: "HEAD" }), 200, "HEAD");
    check(await head.text() === "", "HEAD has no body");
    const tokens = [
        ["expired", jwt({ ...human, iat: exp - 700, exp: exp - 601 })],
        ["wrong audience", jwt({ ...human, aud: ["unrelated"] })],
        ["wrong issuer", jwt({ ...human, iss: "https://other.cloudflareaccess.com" })],
        ["wrong signature", jwt(human, {}, wrongKeys.privateKey)],
        ["wrong algorithm", jwt(human, { alg: "HS256" })],
        ["unknown signing key", jwt(human, { kid: "unknown" })],
        ["future iat", jwt({ ...human, iat: exp - 500 })],
        ["future nbf", jwt({ ...human, nbf: exp - 100 })],
        ["missing JWT despite spoof", null],
        ["admin token on browser route", admin],
        ["wrong Origin", browser, { headers: { origin: "https://other.example.test" } }],
        ["service with browser audience", jwt({ ...service, aud: human.aud })],
        ["both audiences", jwt({ ...human, aud: [...human.aud, ...service.aud] })],
    ];
    for (const [label, token, init] of tokens) await expect(route("/", await token, init ?? get), 403, label);
    await expect(route("/", browser, { method: "POST" }), 405, "no browser POST");
    await expect(route("/", browser, { method: "OPTIONS" }), 405, "no CORS preflight");
    check(requests === 2, "refused requests never reached assets");

    const wire = origin => ({ headers: { upgrade: "websocket", ...(origin && { origin }) } });
    await expect(route("/wire", browser, wire("https://other.example.test")), 403, "upgrade from wrong Origin");
    await expect(route("/wire", browser, wire()), 403, "upgrade without Origin");
    await expect(route("/wire", admin, wire(origin)), 403, "admin token on wire");
    await expect(route("/wire/00000000-0000-0000-0000-000000000001", browser, wire(origin)), 403, "no public redemption");
    check(calls.length === 0, "refusals never reached Home");
    await expect(route("/wire", browser, wire(origin)), 501, "verified upgrade reached Home");
    check(JSON.stringify(calls.shift()) === JSON.stringify(["wire", { principal: email, exp }]), "only signed wire identity");

    await expect(route("/admin/settings", browser), 403, "browser token on admin route");
    await expect(route("/admin/settings", await jwt({ ...human, aud: service.aud })), 403, "human with admin audience");
    await expect(route("/admin/settings", await jwt({ ...service, common_name: "unrelated.access" })), 403, "not the owner");
    await expect(route("/admin/settings", admin, { method: "POST" }), 405, "unsupported admin method");
    await expect(route("/admin/settings", admin, { method: "PUT" }), 428, "settings PUT requires CAS");
    await expect(route("/admin/settings", admin, { method: "PUT", headers: { "if-match": "*" } }), 428, "no wildcard CAS");
    check(calls.length === 0, "invalid admin requests never reached Home");
    const revision = "18446744073709551615";
    for (const [path, method, operation] of [
        ["/admin/settings", "GET", { kind: "getSettings" }],
        ["/admin/settings", "PUT", { kind: "putSettings", expectedRevision: revision }],
        ["/admin/runners/local-runner/pair", "POST", { kind: "pair", runner: "local-runner" }],
        ["/admin/runners/local-runner/unpair", "POST", { kind: "unpair", runner: "local-runner" }],
        ["/admin/import", "POST", { kind: "import" }],
    ]) {
        const body = method === "GET" ? null : "{}";
        await expect(route(path, admin, { method, body, headers: { "if-match": '"' + revision + '"' } }), 501, method + " " + path);
        check(JSON.stringify(calls.shift()) === JSON.stringify(
            ["admin", { principal: env.ACCESS_ADMIN_CLIENT_ID, exp }, operation, body],
        ), "typed admin call with no request headers: " + path);
    }
}
