import { objectStub } from "../adapters.mjs";

const decoder = new TextDecoder("utf-8", { fatal: true });
const encoder = new TextEncoder();
const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
const adminRunner = /^\/admin\/runners\/([a-z][a-z0-9-]{0,31})\/(pair|unpair)$/;
// Preview only: Home refuses it unless HOME_TEST_HOOKS is enabled.
const adminTestPin = /^\/admin\/test\/runner-pins\/([a-z][a-z0-9-]{0,31})$/;
const revisionTag = /^"(0|[1-9][0-9]{0,19})"$/;
const ticketId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const issuerUrl = /^https:\/\/[a-z0-9-]+\.cloudflareaccess\.com$/;
const clockLeeway = 30;
const serviceWorkerPath = "/service-worker.js";
const gatewayStatusPath = "/api/gateway/status";
const settingsPath = "/api/settings";
const runnersStatusPath = "/api/runners/status";
const killSwitch = `self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => {
  event.waitUntil(self.registration.unregister()
    .then(() => self.clients.matchAll())
    .then((clients) => clients.forEach((client) => client.navigate(client.url))));
});
`;
const assetHeaders = [
    "content-type", "content-length", "content-encoding", "content-range",
    "accept-ranges", "etag", "last-modified", "vary",
];
const securityHeaders = {
    "content-security-policy": "default-src 'self'; script-src 'self'; connect-src 'self'; require-trusted-types-for 'script'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
    "cross-origin-opener-policy": "same-origin",
    "cross-origin-resource-policy": "same-origin",
    "permissions-policy": "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), payment=(), usb=()",
    "x-frame-options": "DENY",
    "cache-control": "private, no-store",
};

function decode(value) {
    if (!/^[a-zA-Z0-9_-]+$/.test(value)) throw new Error("bad Access assertion");
    return Uint8Array.from(atob(value.replaceAll("-", "+").replaceAll("_", "/")), c => c.charCodeAt(0));
}

class KeysUnavailable extends Error {}

async function signingKey(issuer, kid, fetchKeys) {
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 5000);
    try {
        const response = await fetchKeys(issuer + "/cdn-cgi/access/certs", {
            redirect: "manual", signal: abort.signal,
            cf: { cacheEverything: true, cacheTtlByStatus: { "200": 60, "201-599": -1 } },
        });
        if (response.status !== 200) throw new Error();
        const { keys } = await response.json();
        const jwk = keys.find(key => key.kid === kid && key.kty === "RSA" && (key.alg ?? "RS256") === "RS256");
        return jwk && await crypto.subtle.importKey("jwk", jwk, algorithm, false, ["verify"]);
    } catch {
        throw new KeysUnavailable();
    } finally {
        clearTimeout(timeout);
    }
}

// The issuer, JOSE and team certs checks follow the runner-link verifier.
async function assertAccess(request, env, admin, fetchKeys) {
    const token = request.headers.get("cf-access-jwt-assertion");
    if (!token || token.length > 8192) throw new Error("missing Access assertion");
    const [header, payload, signature, rest] = token.split(".");
    if (!signature || rest !== undefined) throw new Error("bad Access assertion");
    const jose = JSON.parse(decoder.decode(decode(header)));
    const claims = JSON.parse(decoder.decode(decode(payload)));
    const issuer = env.ACCESS_ISSUER;
    const browserAudience = env.ACCESS_BROWSER_AUD;
    const adminAudience = env.ACCESS_ADMIN_AUD;
    const audience = admin ? adminAudience : browserAudience;
    const otherAudience = admin ? browserAudience : adminAudience;
    const audiences = typeof claims.aud === "string" ? [claims.aud] : claims.aud;
    // A preview deployment may name one service token that acts as a browser
    // principal, for scripted wire clients. Production leaves it unset.
    const serviceBrowser = !admin && !!env.ACCESS_BROWSER_SERVICE_CLIENT_ID
        && claims.common_name === env.ACCESS_BROWSER_SERVICE_CLIENT_ID && !claims.email;
    const principal = admin ? claims.common_name
        : serviceBrowser ? "service:" + claims.common_name : claims.email;
    const now = Math.floor(Date.now() / 1000);
    if (jose.alg !== "RS256" || jose.crit !== undefined
        || typeof jose.kid !== "string" || !jose.kid || jose.kid.length > 128
        || claims.iss !== issuer || claims.type !== "app"
        || !Array.isArray(audiences) || !audiences.includes(audience) || audiences.includes(otherAudience)
        || typeof principal !== "string" || !principal || principal.length > 320
        || (admin ? principal !== env.ACCESS_ADMIN_CLIENT_ID || claims.sub !== "" || !!claims.email
            : claims.common_name !== undefined && !serviceBrowser)
        || !Number.isSafeInteger(claims.exp) || claims.exp <= now
        || !Number.isSafeInteger(claims.iat) || claims.iat > now + clockLeeway || claims.iat >= claims.exp
        || (claims.nbf !== undefined && (!Number.isSafeInteger(claims.nbf)
            || claims.nbf > now + clockLeeway || claims.nbf >= claims.exp))) {
        throw new Error("Access assertion scope refused");
    }

    const bytes = decode(signature);
    const key = await signingKey(issuer, jose.kid, fetchKeys);
    if (!key || !await crypto.subtle.verify(algorithm, key, bytes, encoder.encode(header + "." + payload))
        || claims.exp <= Math.floor(Date.now() / 1000)) {
        throw new Error("Access assertion refused");
    }
    return { principal, exp: claims.exp };
}

// How ingress authenticates a request. The Worker's own entry always uses
// Cloudflare Access; a separate entry module may pass another authenticator.
// `configured` refuses an incomplete deployment, `transport` checks the URL's
// scheme and origin, and `identify` returns the request's identity or throws.
const accessAuth = {
    configured: (env, admin) => issuerUrl.test(env.ACCESS_ISSUER)
        && Boolean(env.ACCESS_BROWSER_AUD) && Boolean(env.ACCESS_ADMIN_AUD)
        && env.ACCESS_BROWSER_AUD !== env.ACCESS_ADMIN_AUD
        && Boolean(admin ? env.ACCESS_ADMIN_CLIENT_ID : env.WEB_ORIGIN),
    transport: url => url.protocol === "https:",
    identify: assertAccess,
};

function secureResponse(response, head = false, headers = new Headers(response.headers)) {
    for (const name of [...headers.keys()]) {
        if (name.startsWith("access-control-") || name === "set-cookie") headers.delete(name);
    }
    for (const [name, value] of Object.entries(securityHeaders)) headers.set(name, value);
    return new Response(head ? null : response.body, { status: response.status, statusText: response.statusText, headers });
}

function status(code, allow) {
    return secureResponse(new Response(null, { status: code, headers: allow && { allow } }));
}

function refuse(category, code = 403) {
    console.warn(category);
    return status(code);
}

function serviceWorkerKillSwitch(head) {
    return secureResponse(new Response(head ? null : killSwitch, {
        headers: {
            "content-type": "text/javascript; charset=utf-8",
            "clear-site-data": '"cache", "storage"',
        },
    }));
}

async function serveAssets(request, assets, url) {
    if (!assets) return status(404);
    const { method } = request;
    const head = method === "HEAD";
    const worker = request.headers.get("service-worker") === "script";
    if (worker && url.pathname !== serviceWorkerPath) return serviceWorkerKillSwitch(head);

    // Never forward any Access, identity or session headers.
    const headers = new Headers();
    const forwarded = worker ? ["accept-encoding"] : ["accept-encoding", "if-modified-since", "if-none-match", "if-range", "range"];
    for (const name of forwarded) {
        if (request.headers.has(name)) headers.set(name, request.headers.get(name));
    }
    const response = await assets.fetch(new Request(url, { method, headers, redirect: "manual" }));
    const retained = new Headers();
    for (const name of assetHeaders) {
        if (response.headers.has(name)) retained.set(name, response.headers.get(name));
    }
    if (response.status >= 300 && response.status < 400 && response.status !== 304) {
        const location = response.headers.get("location");
        if (!location) return refuse("origin", 404);
        let destination;
        try {
            destination = new URL(location, url);
        } catch {
            return refuse("origin", 404);
        }
        if (destination.protocol !== "https:" || destination.origin !== url.origin
            || destination.username || destination.password) return refuse("origin", 404);
        retained.set("location", destination.href);
    }
    // A missing script can come back as a successful HTML SPA fallback.
    if (worker && (response.status !== 200 || !/^(?:text|application)\/(?:java|ecma)script(?:\s*;|$)/i.test(
        retained.get("content-type") ?? "",
    ))) return serviceWorkerKillSwitch(head);
    return secureResponse(response, head, retained);
}

function adminOperation(path, method) {
    if (path === "/admin/settings") {
        if (method === "GET") return { kind: "getSettings" };
        if (method === "PUT") return { kind: "putSettings" };
        return { allow: "GET, PUT" };
    }
    if (path === "/admin/gateway/status") {
        if (method === "GET") return { kind: "gatewayStatus" };
        if (method === "POST") return { kind: "refreshGatewayStatus" };
        return { allow: "GET, POST" };
    }
    const runner = adminRunner.exec(path);
    if (runner?.[2] === "unpair") {
        return method === "POST" || method === "DELETE" ? { kind: "unpair", runner: runner[1] } : { allow: "POST, DELETE" };
    }
    if (runner) return method === "POST" ? { kind: "pair", runner: runner[1] } : { allow: "POST" };
    const staged = adminTestPin.exec(path);
    if (staged) return method === "PUT" ? { kind: "testRunnerPin", runner: staged[1] } : { allow: "PUT" };
    return null;
}

function home(env) {
    return objectStub(env.HOME, "home");
}

function stubStatus(reply) {
    if (reply?.kind === "unsupported") return status(501);
    if (reply?.kind === "refused") return refuse("home");
    return refuse("home", 503);
}

async function serveAdmin(request, env, identity, url) {
    const operation = adminOperation(url.pathname, request.method);
    if (!operation) return refuse("origin");
    if (operation.allow) return status(405, operation.allow);
    if (operation.kind === "putSettings") {
        const revision = revisionTag.exec(request.headers.get("if-match") ?? "");
        if (!revision) return status(428);
        operation.expectedRevision = revision[1];
    }
    const reply = await home(env).admin(identity, operation, request.body);
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (operation.kind === "gatewayStatus" || operation.kind === "refreshGatewayStatus") {
        if (reply.status !== 200 && reply.status !== 503) return refuse("home", 503);
        return secureResponse(reply, false, new Headers({ "content-type": "application/json" }));
    }
    if (reply.status >= 500) return refuse("home", 503);
    if (reply.status === 401 || reply.status === 403) return refuse("home");
    return secureResponse(reply);
}

// Home answers 200 or a degraded 503, both with a JSON status body.
async function serveGatewayStatus(env, identity, method) {
    const reply = method === "POST"
        ? await home(env).refreshGatewayStatus(identity)
        : await home(env).gatewayStatus(identity);
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (reply.status !== 200 && reply.status !== 503) return refuse("home", 503);
    const headers = new Headers({ "content-type": "application/json" });
    return secureResponse(reply, method === "HEAD", headers);
}

// Home's reply keeps only its JSON type and CAS tag; a refusal has no body.
async function serveSettings(request, env, identity) {
    const head = request.method === "HEAD";
    let reply;
    if (request.method === "PUT") {
        const revision = revisionTag.exec(request.headers.get("if-match") ?? "");
        if (!revision) return status(428);
        reply = await home(env).putBrowserSettings(identity, revision[1], request.body);
    } else {
        reply = await home(env).browserSettings(identity);
    }
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (reply.status >= 500) return refuse("home", 503);
    if (reply.status === 401 || reply.status === 403) return refuse("home");
    if (reply.status !== 200) return status(reply.status);
    const headers = new Headers({ "content-type": "application/json" });
    const tag = reply.headers.get("etag");
    if (tag !== null && revisionTag.test(tag)) headers.set("etag", tag);
    return secureResponse(reply, head, headers);
}

async function serveRunnersStatus(env, identity, head) {
    const reply = await home(env).runnersStatus(identity);
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (reply.status !== 200) return refuse("home", 503);
    return secureResponse(reply, head, new Headers({ "content-type": "application/json" }));
}

async function serveWire(env, identity) {
    const stub = home(env);
    const reply = await stub.openWire(identity);
    if (reply?.kind !== "upgrade" || typeof reply.ticket !== "string" || !ticketId.test(reply.ticket)) {
        return stubStatus(reply);
    }
    // workerd cannot serialize a WebSocket over RPC. The Home must consume
    // this private one-use ticket and recheck the saved admission on fetch.
    const response = await stub.fetch("https://home.invalid/wire/" + reply.ticket, {
        headers: { upgrade: "websocket" },
    });
    if (response.status === 101) return response;
    return refuse("home", response.status >= 500 ? 503 : 403);
}

export async function serveIngress(request, env, fetchKeys = fetch, auth = accessAuth) {
    let category = "config";
    try {
        const url = new URL(request.url);
        const path = url.pathname;
        const query = url.href.includes("?");
        const method = request.method;
        const upgrade = request.headers.get("upgrade");
        const admin = path === "/admin" || path.startsWith("/admin/");
        if (!auth.configured(env, admin)) return refuse("config", 503);
        // Only browser settings (PUT) and gateway status refresh (POST) mutate outside /admin.
        const settings = path === settingsPath;
        const gatewayStatus = path === gatewayStatusPath;
        if (!admin && method !== "GET" && method !== "HEAD"
            && !(settings && method === "PUT")
            && !(gatewayStatus && method === "POST")) {
            return status(405, settings ? "GET, HEAD, PUT" : gatewayStatus ? "GET, HEAD, POST" : "GET, HEAD");
        }
        const origin = request.headers.get("origin");
        const host = request.headers.get("host");
        if (!auth.transport(url, env) || (host !== null && host.toLowerCase() !== url.host)) return refuse("origin");
        if (admin ? origin !== null || query || upgrade !== null
            : url.origin !== env.WEB_ORIGIN
                || (origin !== null && origin !== env.WEB_ORIGIN)
                || (upgrade !== null && (path !== "/wire" || method !== "GET"
                    || upgrade.toLowerCase() !== "websocket" || origin !== env.WEB_ORIGIN || query))
                || (path === "/wire" && upgrade === null)
                // A write must come from the app itself: Origin is required.
                || ((method === "PUT" || method === "POST") && origin !== env.WEB_ORIGIN)
                || ((settings || gatewayStatus || path === runnersStatusPath) && query)) return refuse("origin");

        category = "assertion";
        const identity = await auth.identify(request, env, admin, fetchKeys);
        if (admin || upgrade !== null) {
            category = "home";
            return admin ? await serveAdmin(request, env, identity, url) : await serveWire(env, identity);
        }
        if (gatewayStatus) {
            category = "home";
            return await serveGatewayStatus(env, identity, method);
        }
        if (settings) {
            category = "home";
            return await serveSettings(request, env, identity);
        }
        if (path === runnersStatusPath) {
            category = "home";
            return await serveRunnersStatus(env, identity, method === "HEAD");
        }
        category = "config";
        return await serveAssets(request, env.ASSETS, url);
    } catch (error) {
        if (error instanceof KeysUnavailable) return refuse("keys", 503);
        return refuse(category, category === "assertion" ? 403 : 503);
    }
}
