import { objectStub } from "../adapters.mjs";
import { KeysUnavailable, accessIssuer, verifyAccess } from "./access.mjs";

import {
    initSync, ingress_asset, ingress_decide, ingress_etag, ingress_headers, ingress_retain_header, ingress_ticket,
} from "../plakd_cloudflare.js";
import wasm from "../plakd_cloudflare_bg.wasm";

// Only used when the wasm policy itself cannot start. The Node test checks
// this fallback against Rust's headers after a successful retry.
const startupHeaders = {
    "content-security-policy": "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; require-trusted-types-for 'script'; trusted-types svelte-trusted-html plak-service-worker; frame-ancestors 'none'; form-action 'none'; object-src 'none'; base-uri 'none'",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
    "cross-origin-opener-policy": "same-origin",
    "cross-origin-resource-policy": "same-origin",
    "permissions-policy": "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), payment=(), usb=()",
    "x-frame-options": "DENY",
    "cache-control": "private, no-store",
};

let securityHeaders;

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
    return { [admin ? "owner" : "user"]: { principal, exp: claims.exp } };
}

// How ingress authenticates a request. The Worker's own entry always uses
// Cloudflare Access; a separate entry module may pass another authenticator.
// `identify` returns the verified role and identity, never the credential.
const accessAuth = {
    configured: (env, admin) => accessIssuer(env.ACCESS_ISSUER)
        && Boolean(env.ACCESS_BROWSER_AUD) && Boolean(env.ACCESS_ADMIN_AUD)
        && env.ACCESS_BROWSER_AUD !== env.ACCESS_ADMIN_AUD
        && Boolean(admin ? env.ACCESS_ADMIN_CLIENT_ID : env.WEB_ORIGIN),
    identify: assertAccess,
};

function refuse(code, category = "home", headers = securityHeaders ?? startupHeaders) {
    console.warn(category);
    return new Response(null, { status: code, headers });
}

function secure(reply, head, headers, policy = securityHeaders) {
    for (const [name, value] of Object.entries(policy)) headers.set(name, value);
    return new Response(head ? null : reply.body, { status: reply.status, statusText: reply.statusText, headers });
}

function select(headers, names) {
    const selected = new Headers();
    for (const name of names) if (headers.has(name)) selected.set(name, headers.get(name));
    return selected;
}

async function serveAssets(request, assets, url, plan) {
    const head = request.method === "HEAD";
    let reply;
    let location = "";
    if (!plan.kill) {
        const headers = select(request.headers, plan.forward);
        reply = await assets.fetch(new Request(url, { method: request.method, headers, redirect: "manual" }));
        const target = reply.headers.get("location");
        if (target && URL.canParse(target, url)) location = new URL(target, url).href;
    }
    const result = JSON.parse(ingress_asset(url.origin, plan.worker, reply?.status, location,
        reply?.headers.get("content-type") ?? ""));
    if (result.kind === "missing") return refuse(404, "origin");
    if (result.kind === "kill") return new Response(head ? null : result.body, { headers: result.headers });
    const retained = select(reply.headers, result.retain);
    if (result.location) retained.set("location", result.location);
    return secure(reply, head, retained, plan.securityHeaders);
}

function stubStatus(reply) {
    if (reply?.kind === "unsupported") return refuse(501);
    return refuse(reply?.kind === "refused" ? 403 : 503);
}

function jsonReply(reply, head, ...statuses) {
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (!statuses.includes(reply.status)) return refuse(503);
    return secure(reply, head, new Headers({ "content-type": "application/json" }));
}

async function serveAdmin(home, identity, operation, body) {
    const reply = await home.admin(identity, operation, body);
    if (operation.kind === "gatewayStatus" || operation.kind === "refreshGatewayStatus") {
        return jsonReply(reply, false, 200, 503);
    }
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (reply.status >= 500) return refuse(503);
    if (reply.status === 401 || reply.status === 403) return refuse(403);
    const headers = new Headers(reply.headers);
    for (const name of [...headers.keys()]) {
        if (!ingress_retain_header(name)) headers.delete(name);
    }
    return secure(reply, false, headers);
}

function settingsReply(reply, head, write) {
    if (!(reply instanceof Response)) return stubStatus(reply);
    if (reply.status >= 500) return refuse(503);
    if (reply.status === 401 || reply.status === 403) return refuse(403);
    if (reply.status === 400 && write) {
        return secure(reply, false, new Headers({ "content-type": "text/plain; charset=utf-8" }));
    }
    if (reply.status !== 200) return refuse(reply.status);
    const headers = new Headers({ "content-type": "application/json" });
    const tag = reply.headers.get("etag");
    if (tag !== null && ingress_etag(tag)) headers.set("etag", tag);
    return secure(reply, head, headers);
}

function projectReply(reply, head) {
    // These carry no body; a refused save explains itself in JSON.
    if ([204, 404, 412, 428].includes(reply?.status)) return secure(reply, true, new Headers());
    if (reply?.status === 400 && reply.body === null) return refuse(400);
    return jsonReply(reply, head, 200, 400, 409, 422);
}

async function serveApi(home, id, op, body, head) {
    switch (op.kind) {
        case "getSettings": return settingsReply(await home.browserSettings(id), head, false);
        case "putSettings": return settingsReply(await home.putBrowserSettings(id, op.expectedRevision, body), head, true);
        case "gatewayStatus": return jsonReply(await home.gatewayStatus(id), head, 200, 503);
        case "refreshGatewayStatus": return jsonReply(await home.refreshGatewayStatus(id), head, 200, 503);
        case "gatewayAccounts": return jsonReply(await home.gatewayAccounts(id), head, 200, 503);
        case "gatewayAccount": return jsonReply(await home.gatewayAccount(id, op.account, op.refresh), head, 200, 404, 503);
        case "signIn": {
            const reply = await home.signIn(id, op.step, body);
            if (reply instanceof Response && reply.status === 400) return refuse(400);
            return jsonReply(reply, head, 200, 422);
        }
        case "runnersStatus": return jsonReply(await home.runnersStatus(id), head, 200);
        case "machines": return jsonReply(await home.machines(id), head, 200);
        case "machine": return jsonReply(await home.machine(id, op.runner), head, 200, 404);
        case "runnerDirectories": {
            const reply = await home.runnerDirectories(id, op.runner, body);
            if (reply instanceof Response && (reply.status === 400 || reply.status === 404)) return refuse(reply.status);
            return jsonReply(reply, head, 200);
        }
        case "listProjects": case "putProject": case "deleteProject":
        case "runnerClones": case "runnerFolder": case "runnerRepositories":
            return projectReply(await home.projects(id, op, body), head);
        case "sessionRead": return jsonReply(await home.sessionRead(id, op.session, op.route, body), head,
            200, 400, 404, 409, 422, 501, 502, 503, 504);
        default: return refuse(503);
    }
}

async function serveWire(home, identity) {
    const reply = await home.openWire(identity);
    if (reply?.kind !== "upgrade" || typeof reply.ticket !== "string") return stubStatus(reply);
    const target = ingress_ticket(reply.ticket);
    if (!target) return refuse(503);
    // workerd cannot serialize a WebSocket over RPC. Home consumes this
    // private one-use ticket and rechecks the saved admission on fetch.
    const response = await home.fetch(target, { headers: { upgrade: "websocket" } });
    return response.status === 101 ? response : refuse(response.status >= 500 ? 503 : 403);
}

export async function serveIngress(request, env, fetchKeys = fetch, auth = accessAuth) {
    let category = "config";
    try {
        if (!securityHeaders) {
            initSync({ module: wasm });
            securityHeaders = JSON.parse(ingress_headers());
        }
        const url = new URL(request.url);
        const { headers, method } = request;
        const descriptor = {
            method, targetOrigin: url.protocol + "//" + url.host, path: url.pathname, query: url.href.includes("?"),
            host: headers.get("host"), origin: headers.get("origin"), upgrade: headers.get("upgrade"),
            contentType: headers.get("content-type"), ifMatch: headers.get("if-match"),
            secFetchSite: headers.get("sec-fetch-site"), serviceWorker: headers.get("service-worker"),
        };
        const config = {
            webOrigin: env.WEB_ORIGIN ?? "", loopback: auth.loopback === true, cookieAuth: false,
            userConfigured: auth.configured(env, false), ownerConfigured: auth.configured(env, true),
            assets: !!env.ASSETS, preview: env.HOME_TEST_HOOKS === "enabled",
        };
        const decide = outcome => JSON.parse(ingress_decide(JSON.stringify([descriptor, config, outcome])));
        let verdict = decide(null);
        if (verdict.kind === "authenticate") {
            category = "assertion";
            const outcome = await auth.identify(request, env, verdict.role === "owner", fetchKeys);
            category = "config";
            verdict = decide(outcome);
        }
        if (verdict.kind === "reject") return refuse(verdict.status, verdict.category, verdict.headers);
        const { identity, route } = verdict;
        if (route.kind === "staticAsset") return await serveAssets(request, env.ASSETS, url, route.operation);
        category = "home";
        const home = objectStub(env.HOME, "home");
        switch (route.kind) {
            case "admin": return await serveAdmin(home, identity, route.operation, request.body);
            case "browserWireUpgrade": return await serveWire(home, identity);
            case "browserApi": return await serveApi(home, identity, route.operation, request.body, method === "HEAD");
            default: return refuse(503);
        }
    } catch (error) {
        if (error instanceof KeysUnavailable) return refuse(503, "keys");
        return refuse(category === "assertion" ? 403 : 503, category);
    }
}
