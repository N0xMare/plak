// The loopback authenticator of the self-hosted local host. Only
// worker-local.mjs, the entry of local/plak-local.capnp, passes it to
// `serveIngress`; the Cloudflare Worker's entry never imports it.
//
// It admits plain HTTP on exactly the configured loopback origin, and only
// when the configuration is complete and carries no Cloudflare Access binding.
// The browser presents the local browser token, as the HttpOnly cookie that
// `localSignIn` sets or as a bearer header; /admin presents the owner token as
// a bearer header and acts as the Home owner.
const encoder = new TextEncoder();
const loopbackOrigin = /^http:\/\/(?:127\.0\.0\.1|localhost|\[::1\]):[1-9][0-9]{0,4}$/;
const secretToken = /^[A-Za-z0-9_-]{32,256}$/;
// A browser identity lasts as long as a typical Access session; an admin
// identity covers one request.
const browserTtl = 12 * 60 * 60;
const adminTtl = 60;
const cookieName = "plak_local";
const cookieMaxAge = 7 * 24 * 60 * 60;

/** Whether `env` is a complete local configuration with no Access binding. */
export function localConfigured(env) {
    return env.PLAK_LOCAL_MODE === "loopback"
        && env.ACCESS_ISSUER === undefined && env.ACCESS_BROWSER_AUD === undefined
        && env.ACCESS_ADMIN_AUD === undefined && env.ACCESS_BROWSER_SERVICE_CLIENT_ID === undefined
        && loopbackOrigin.test(env.WEB_ORIGIN ?? "")
        && typeof env.LOCAL_PRINCIPAL === "string" && env.LOCAL_PRINCIPAL.length > 0
        && env.LOCAL_PRINCIPAL.length <= 320
        && typeof env.ACCESS_ADMIN_CLIENT_ID === "string" && env.ACCESS_ADMIN_CLIENT_ID.length > 0
        && env.ACCESS_ADMIN_CLIENT_ID !== env.LOCAL_PRINCIPAL
        && secretToken.test(env.LOCAL_ADMIN_TOKEN ?? "")
        && secretToken.test(env.LOCAL_BROWSER_TOKEN ?? "")
        && env.LOCAL_BROWSER_TOKEN !== env.LOCAL_ADMIN_TOKEN;
}

async function sameSecret(presented, expected) {
    if (!secretToken.test(presented ?? "")) return false;
    const digest = async text => new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(text)));
    const [a, b] = await Promise.all([digest(presented), digest(expected)]);
    let difference = 0;
    for (let index = 0; index < a.length; index++) difference |= a[index] ^ b[index];
    return difference === 0;
}

function bearer(request) {
    const header = request.headers.get("authorization");
    if (header === null) return null;
    return header.startsWith("Bearer ") ? header.slice("Bearer ".length) : "";
}

// Exactly one session cookie, or none.
function sessionCookie(request) {
    const values = (request.headers.get("cookie") ?? "").split(";")
        .map(part => part.trim())
        .filter(part => part.startsWith(cookieName + "="))
        .map(part => part.slice(cookieName.length + 1));
    return values.length === 1 ? values[0] : null;
}

function sameHost(request, url) {
    const host = request.headers.get("host");
    return host === null || host.toLowerCase() === url.host;
}

export const localAuth = {
    loopback: true,
    configured: env => localConfigured(env),
    transport: (url, env) => url.protocol === "http:" && url.origin === env.WEB_ORIGIN,
    async identify(request, env, admin) {
        const now = Math.floor(Date.now() / 1000);
        if (admin) {
            if (!await sameSecret(bearer(request), env.LOCAL_ADMIN_TOKEN)) {
                throw new Error("local owner token refused");
            }
            return { owner: { principal: env.ACCESS_ADMIN_CLIENT_ID, exp: now + adminTtl } };
        }
        // An explicit Authorization header is the whole credential.
        const presented = request.headers.has("authorization") ? bearer(request) : sessionCookie(request);
        if (!await sameSecret(presented, env.LOCAL_BROWSER_TOKEN)) throw new Error("local browser token refused");
        return { user: { principal: env.LOCAL_PRINCIPAL, exp: now + browserTtl } };
    },
};

function signInReply(status, headers = {}) {
    return new Response(null, {
        status,
        headers: {
            "cache-control": "no-store",
            "referrer-policy": "no-referrer",
            "x-content-type-options": "nosniff",
            "x-frame-options": "DENY",
            ...headers,
        },
    });
}

/**
 * The one-click sign-in `GET /?token=<browser token>`: sets the browser
 * token as an HttpOnly, SameSite=Strict cookie and redirects to `/`, so the
 * token leaves the address bar and history. `null` for any other request.
 */
export async function localSignIn(request, env) {
    const url = new URL(request.url);
    if (url.pathname !== "/" || !url.searchParams.has("token") || !localConfigured(env)) return null;
    const origin = request.headers.get("origin");
    if (request.method !== "GET" || !localAuth.transport(url, env) || !sameHost(request, url)
        || (origin !== null && origin !== env.WEB_ORIGIN) || [...url.searchParams.keys()].length !== 1
        || !await sameSecret(url.searchParams.get("token"), env.LOCAL_BROWSER_TOKEN)) {
        return signInReply(403);
    }
    return signInReply(302, {
        location: "/",
        "set-cookie": `${cookieName}=${env.LOCAL_BROWSER_TOKEN}; Path=/; Max-Age=${cookieMaxAge}; HttpOnly; SameSite=Strict`,
    });
}
