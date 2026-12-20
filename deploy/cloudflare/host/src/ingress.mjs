import { objectStub } from "../adapters.mjs";
import { KeysUnavailable, accessIssuer, verifyAccess } from "./access.mjs";

const adminRunner = /^\/admin\/runners\/([a-z][a-z0-9-]{0,31})\/(pair|unpair)$/;
// Preview only: Home refuses it unless HOME_TEST_HOOKS is enabled.
const adminTestPin = /^\/admin\/test\/runner-pins\/([a-z][a-z0-9-]{0,31})$/;
const adminExport = /^\/admin\/sessions\/([A-Za-z0-9][A-Za-z0-9._-]{0,127})\/export$/;
const revisionTag = /^"(0|[1-9][0-9]{0,19})"$/;
const ticketId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const serviceWorkerPath = "/service-worker.js";
const gatewayStatusPath = "/api/gateway/status";
const gatewayAccountsPath = "/api/gateway/accounts";
const gatewayAccountPrefix = "/api/gateway/account/";
// The gateway's account grammar: a provider and an optional named account.
const gatewayAccountPath = /^\/api\/gateway\/account\/([a-z][a-z0-9-]{0,31}(?:\/[a-z][a-z0-9-]{0,31})?)$/;
const settingsPath = "/api/settings";
const runnersStatusPath = "/api/runners/status";
const runnerDirectoriesPath = /^\/api\/runners\/([a-z][a-z0-9-]{0,31})\/dirs$/;
const sessionPrefix = "/api/sessions/";
// A session id and one of its workspace or process reads.
const sessionReadPath = /^\/api\/sessions\/([A-Za-z0-9][A-Za-z0-9._-]{0,127})\/(files\/list|files\/read|files\/search|changes\/status|changes\/diff|processes)$/;
// Home's JSON answers to a session read; any other status is a 503.
const sessionReadStatuses = [200, 400, 404, 409, 422, 501, 502, 503, 504];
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
    // The web client's own build policy: its Trusted Types policies are named.
    "content-security-policy": "default-src 'self'; script-src 'self'; connect-src 'self'; require-trusted-types-for 'script'; trusted-types svelte-trusted-html plak-service-worker; frame-ancestors 'none'; form-action 'none'; object-src 'none'; base-uri 'none'",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
    "cross-origin-opener-policy": "same-origin",
    "cross-origin-resource-policy": "same-origin",
    "permissions-policy": "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), payment=(), usb=()",
    "x-frame-options": "DENY",
    "cache-control": "private, no-store",
};

// The issuer, JOSE, clock and certs checks are shared with the runner-link Worker.
async function assertAccess(request, env, admin, fetchKeys) {
    const browserAudience = env.ACCESS_BROWSER_AUD;
    const adminAudience = env.ACCESS_ADMIN_AUD;
    const audience = admin ? adminAudience : browserAudience;
    const otherAudience = admin ? browserAudience : adminAudience;
    let principal;
    const claims = await verifyAccess(request, env.ACCESS_ISSUER, (claims, audiences) => {
        // A deployment may name one service token that acts as a browser
        // principal, for the `plak` CLI and other scripted wire clients.
        const serviceBrowser = !admin && !!env.ACCESS_BROWSER_SERVICE_CLIENT_ID
            && claims.common_name === env.ACCESS_BROWSER_SERVICE_CLIENT_ID && !claims.email;
        principal = admin ? claims.common_name
            : serviceBrowser ? "service:" + claims.common_name : claims.email;
        return audiences.includes(audience) && !audiences.includes(otherAudience)
            && typeof principal === "string" && !!principal && principal.length <= 320
            && (admin ? principal === env.ACCESS_ADMIN_CLIENT_ID && claims.sub === "" && !claims.email
                : claims.common_name === undefined || serviceBrowser);
    }, fetchKeys);
    return { principal, exp: claims.exp };
}

// How ingress authenticates a request. The Worker's own entry always uses
// Cloudflare Access; a separate entry module may pass another authenticator.
// `configured` refuses an incomplete deployment, `transport` checks the URL's
// scheme and origin, and `identify` returns the request's identity or throws.
const accessAuth = {
    configured: (env, admin) => accessIssuer(env.ACCESS_ISSUER)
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
        if (destination.protocol !== url.protocol || destination.origin !== url.origin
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
    if (path === "/admin/diagnostics") return method === "GET" ? { kind: "diagnostics" } : { allow: "GET" };
    if (path === "/admin/import") return method === "POST" ? { kind: "importSession" } : { allow: "POST" };
    const exported = adminExport.exec(path);
    if (exported) return method === "GET" ? { kind: "exportSession", session: exported[1] } : { allow: "GET" };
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

// Home's JSON reply keeps only its type; any status it may not answer is a 503.
function jsonReply(reply, head, ...statuses) {
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (!statuses.includes(reply.status)) return refuse("home", 503);
    return secureResponse(reply, head, new Headers({ "content-type": "application/json" }));
}

// Home answers 200 or a degraded 503, both with a JSON status body.
async function serveGatewayStatus(env, identity, method) {
    const reply = method === "POST"
        ? await home(env).refreshGatewayStatus(identity)
        : await home(env).gatewayStatus(identity);
    return jsonReply(reply, method === "HEAD", 200, 503);
}

// One account: `POST` is that account's explicit refresh. An account the
// gateway does not custody answers 404, also with a JSON body.
async function serveGatewayAccount(env, identity, account, method) {
    const reply = await home(env).gatewayAccount(identity, account, method === "POST");
    return jsonReply(reply, method === "HEAD", 200, 404, 503);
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
    // A refused write's 400 carries its reason as text.
    if (reply.status === 400 && request.method === "PUT") {
        return secureResponse(reply, false, new Headers({ "content-type": "text/plain; charset=utf-8" }));
    }
    if (reply.status !== 200) return status(reply.status);
    const headers = new Headers({ "content-type": "application/json" });
    const tag = reply.headers.get("etag");
    if (tag !== null && revisionTag.test(tag)) headers.set("etag", tag);
    return secureResponse(reply, head, headers);
}

async function serveRunnersStatus(env, identity, head) {
    return jsonReply(await home(env).runnersStatus(identity), head, 200);
}

// The workspace picker's read. Home answers 200 with a JSON listing, or a
// bare 400 for a body outside its bounds and 404 for an unpaired runner.
async function serveRunnerDirectories(request, env, identity, runner) {
    const reply = await home(env).runnerDirectories(identity, runner, request.body);
    if (reply instanceof Response && (reply.status === 400 || reply.status === 404)) return status(reply.status);
    return jsonReply(reply, false, 200);
}

// A session's workspace or process read. Home answers JSON: the route's body
// on 200, or `{error}` on a refusal; the browser never names a runner or path.
async function serveSessionRead(request, env, identity, session, route) {
    return jsonReply(await home(env).sessionRead(identity, session, route, request.body), false,
        ...sessionReadStatuses);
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
        // Outside /admin only browser settings (PUT), a gateway refresh (POST),
        // a runner directory listing and a session read (POST, and nothing
        // else) take a body.
        const settings = path === settingsPath;
        const gatewayStatus = path === gatewayStatusPath;
        const gatewayAccount = gatewayAccountPath.exec(path)?.[1];
        const runnerDirectories = runnerDirectoriesPath.exec(path)?.[1];
        const sessionPath = path.startsWith(sessionPrefix);
        const sessionRead = sessionReadPath.exec(path);
        if ((runnerDirectories || sessionRead) && method !== "POST") return status(405, "POST");
        const write = settings ? "PUT"
            : gatewayStatus || gatewayAccount || runnerDirectories || sessionRead ? "POST" : null;
        if (!admin && method !== "GET" && method !== "HEAD" && method !== write) {
            return status(405, write ? "GET, HEAD, " + write : "GET, HEAD");
        }
        const api = settings || gatewayStatus || path === gatewayAccountsPath
            || path.startsWith(gatewayAccountPrefix) || path === runnersStatusPath || runnerDirectories
            || sessionPath;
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
                || (api && query)) return refuse("origin");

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
        if (path === gatewayAccountsPath) {
            category = "home";
            return jsonReply(await home(env).gatewayAccounts(identity), method === "HEAD", 200, 503);
        }
        if (path.startsWith(gatewayAccountPrefix)) {
            // Outside the account grammar there is no such account, and no asset either.
            if (!gatewayAccount) return status(404);
            category = "home";
            return await serveGatewayAccount(env, identity, gatewayAccount, method);
        }
        if (settings) {
            category = "home";
            return await serveSettings(request, env, identity);
        }
        if (path === runnersStatusPath) {
            category = "home";
            return await serveRunnersStatus(env, identity, method === "HEAD");
        }
        if (runnerDirectories) {
            category = "home";
            return await serveRunnerDirectories(request, env, identity, runnerDirectories);
        }
        if (sessionPath) {
            // Outside the session grammar there is no such read, and no asset either.
            if (!sessionRead) return status(404);
            category = "home";
            return await serveSessionRead(request, env, identity, sessionRead[1], sessionRead[2]);
        }
        category = "config";
        return await serveAssets(request, env.ASSETS, url);
    } catch (error) {
        if (error instanceof KeysUnavailable) return refuse("keys", 503);
        return refuse(category, category === "assertion" ? 403 : 503);
    }
}
