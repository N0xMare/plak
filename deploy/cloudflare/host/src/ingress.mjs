import { objectStub } from "../adapters.mjs";

const decoder = new TextDecoder("utf-8", { fatal: true });
const encoder = new TextEncoder();
const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
const adminRunner = /^\/admin\/runners\/([a-z][a-z0-9-]{0,31})\/(pair|unpair)$/;
const revisionTag = /^"(0|[1-9][0-9]{0,19})"$/;
const ticketId = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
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
    const principal = admin ? claims.common_name : claims.email;
    const now = Math.floor(Date.now() / 1000);
    if (!/^https:\/\/[a-z0-9-]+\.cloudflareaccess\.com$/.test(issuer)
        || !browserAudience || !adminAudience || browserAudience === adminAudience
        || jose.alg !== "RS256" || jose.crit !== undefined
        || typeof jose.kid !== "string" || !jose.kid || jose.kid.length > 128
        || claims.iss !== issuer || claims.type !== "app"
        || !Array.isArray(claims.aud) || !claims.aud.includes(audience) || claims.aud.includes(otherAudience)
        || typeof principal !== "string" || !principal || principal.length > 320
        || (admin ? principal !== env.ACCESS_ADMIN_CLIENT_ID || claims.sub !== "" || !!claims.email
            : claims.common_name !== undefined)
        || !Number.isSafeInteger(claims.exp) || claims.exp <= now
        || !Number.isSafeInteger(claims.iat) || claims.iat > now + 30 || claims.iat >= claims.exp
        || (claims.nbf !== undefined && (!Number.isSafeInteger(claims.nbf) || claims.nbf > now))) {
        throw new Error("Access assertion scope refused");
    }

    const response = await fetchKeys(issuer + "/cdn-cgi/access/certs", {
        redirect: "manual", signal: AbortSignal.timeout(5000),
        cf: { cacheEverything: true, cacheTtlByStatus: { "200": 60, "201-599": -1 } },
    });
    if (response.status !== 200) throw new Error("Access verification unavailable");
    const { keys } = await response.json();
    const jwk = keys.find(key => key.kid === jose.kid && key.kty === "RSA" && (key.alg ?? "RS256") === "RS256");
    if (!jwk) throw new Error("Access signing key unavailable");
    const key = await crypto.subtle.importKey("jwk", jwk, algorithm, false, ["verify"]);
    if (!await crypto.subtle.verify(algorithm, key, decode(signature), encoder.encode(header + "." + payload))
        || claims.exp <= Math.floor(Date.now() / 1000)) {
        throw new Error("Access assertion refused");
    }
    return { principal, exp: claims.exp };
}

function secureResponse(response, head = false) {
    const headers = new Headers(response.headers);
    for (const name of [...headers.keys()]) {
        if (name.startsWith("access-control-") || name === "set-cookie") headers.delete(name);
    }
    for (const [name, value] of Object.entries(securityHeaders)) headers.set(name, value);
    return new Response(head ? null : response.body, { status: response.status, statusText: response.statusText, headers });
}

function status(code, allow) {
    return secureResponse(new Response(null, { status: code, headers: allow && { allow } }));
}

function adminOperation(path, method) {
    if (path === "/admin/settings") {
        if (method === "GET") return { kind: "getSettings" };
        if (method === "PUT") return { kind: "putSettings" };
        return { allow: "GET, PUT" };
    }
    if (path === "/admin/import") return method === "POST" ? { kind: "import" } : { allow: "POST" };
    const runner = adminRunner.exec(path);
    if (runner) return method === "POST" ? { kind: runner[2], runner: runner[1] } : { allow: "POST" };
    return null;
}

function home(env) {
    return objectStub(env.HOME, "home");
}

function stubStatus(reply) {
    return status(reply?.kind === "retry_later" ? 503 : reply?.kind === "unsupported" ? 501 : 403);
}

async function serveAdmin(request, env, identity, url, upgrade) {
    if (url.search || upgrade !== null) return status(403);
    const operation = adminOperation(url.pathname, request.method);
    if (!operation) return status(403);
    if (operation.allow) return status(405, operation.allow);
    if (operation.kind === "putSettings") {
        const revision = revisionTag.exec(request.headers.get("if-match") ?? "");
        if (!revision) return status(428);
        operation.expectedRevision = revision[1];
    }
    const reply = await home(env).admin(identity, operation, request.body);
    return reply instanceof Response ? secureResponse(reply) : stubStatus(reply);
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
    return response.status === 101 ? response : status(403);
}

export async function serveIngress(request, env, fetchKeys = fetch) {
    try {
        const url = new URL(request.url);
        if (url.protocol !== "https:") return status(403);
        const path = url.pathname;
        const method = request.method;
        const upgrade = request.headers.get("upgrade");
        const admin = path === "/admin" || path.startsWith("/admin/");
        if (admin) {
            const identity = await assertAccess(request, env, true, fetchKeys);
            return await serveAdmin(request, env, identity, url, upgrade);
        }
        if (method !== "GET" && method !== "HEAD") return status(405, "GET, HEAD");
        const origin = request.headers.get("origin");
        if (url.origin !== env.WEB_ORIGIN
            || (origin !== null && origin !== env.WEB_ORIGIN)
            || (upgrade !== null && (path !== "/wire" || method !== "GET"
                || upgrade.toLowerCase() !== "websocket" || origin !== env.WEB_ORIGIN || url.search))
            || (path === "/wire" && upgrade === null)) return status(403);

        const identity = await assertAccess(request, env, false, fetchKeys);
        if (upgrade !== null) return await serveWire(env, identity);

        // Construct an asset request with only enrolled HTTP representation
        // headers. Never forward any Access, identity or session headers.
        const headers = new Headers();
        for (const name of ["accept-encoding", "if-modified-since", "if-none-match", "if-range", "range"]) {
            if (request.headers.has(name)) headers.set(name, request.headers.get(name));
        }
        const response = await env.ASSETS.fetch(new Request(url, { method, headers, redirect: "manual" }));
        return secureResponse(response, method === "HEAD");
    } catch {
        return status(403);
    }
}
