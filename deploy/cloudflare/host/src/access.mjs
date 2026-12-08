// Cloudflare Access assertion verification shared by the hosted Worker's
// ingress and the runner-link Worker. Each caller checks its own audience and
// principal; this module owns the token, JOSE, issuer, clock and signature
// rules.

const decoder = new TextDecoder("utf-8", { fatal: true });
const encoder = new TextEncoder();
const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
const issuerUrl = /^https:\/\/[a-z0-9-]+\.cloudflareaccess\.com$/;
// Seconds of clock skew allowed on `iat` and `nbf`.
const clockLeeway = 30;
// How long an imported signing key is reused, matching the certs cache TTL,
// and how many are kept per fetcher.
const keyTtl = 60_000;
const keyLimit = 16;
const importedKeys = new WeakMap();

// Access certificates could not be read: the caller answers 503, not 403.
export class KeysUnavailable extends Error {}

export function accessIssuer(issuer) {
    return typeof issuer === "string" && issuerUrl.test(issuer);
}

function decode(value) {
    if (!/^[a-zA-Z0-9_-]+$/.test(value)) throw new Error("bad Access assertion");
    return Uint8Array.from(atob(value.replaceAll("-", "+").replaceAll("_", "/")), c => c.charCodeAt(0));
}

async function fetchSigningKey(issuer, kid, fetchKeys) {
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 5000);
    try {
        // Only a 200 is cached: an outage or error page must not pin a refusal.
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

// Imported keys are cached per fetcher and (issuer, kid) for `keyTtl`, so a
// warm isolate verifies without fetching or importing. An unknown kid is
// never cached and always reads the certs.
async function signingKey(issuer, kid, fetchKeys) {
    let cache = importedKeys.get(fetchKeys);
    if (!cache) importedKeys.set(fetchKeys, cache = new Map());
    const name = issuer + " " + kid;
    const now = Date.now();
    const cached = cache.get(name);
    if (cached && cached.expires > now) return cached.key;
    const key = await fetchSigningKey(issuer, kid, fetchKeys);
    cache.delete(name);
    if (key) {
        if (cache.size >= keyLimit) cache.clear();
        cache.set(name, { key, expires: now + keyTtl });
    }
    return key;
}

// Verifies the request's Access assertion for `issuer` and returns its
// claims. `scoped(claims, audiences)` is the caller's audience and principal
// check; `audiences` is the `aud` claim as an array. Throws on any refusal,
// with [`KeysUnavailable`] when the certs could not be read.
export async function verifyAccess(request, issuer, scoped, fetchKeys = fetch) {
    const token = request.headers.get("cf-access-jwt-assertion");
    if (!token || token.length > 8192) throw new Error("missing Access assertion");
    const [header, payload, signature, rest] = token.split(".");
    if (!signature || rest !== undefined) throw new Error("bad Access assertion");
    const jose = JSON.parse(decoder.decode(decode(header)));
    const claims = JSON.parse(decoder.decode(decode(payload)));
    // Access issues a single audience as a string, several as an array.
    const audiences = typeof claims.aud === "string" ? [claims.aud] : claims.aud;
    const now = Math.floor(Date.now() / 1000);
    if (!accessIssuer(issuer)
        || jose.alg !== "RS256" || jose.crit !== undefined
        || typeof jose.kid !== "string" || !jose.kid || jose.kid.length > 128
        || claims.iss !== issuer || claims.type !== "app" || !Array.isArray(audiences)
        || !Number.isSafeInteger(claims.exp) || claims.exp <= now
        || !Number.isSafeInteger(claims.iat) || claims.iat > now + clockLeeway || claims.iat >= claims.exp
        || (claims.nbf !== undefined && (!Number.isSafeInteger(claims.nbf)
            || claims.nbf > now + clockLeeway || claims.nbf >= claims.exp))
        || !scoped(claims, audiences)) {
        throw new Error("Access assertion scope refused");
    }
    const key = await signingKey(issuer, jose.kid, fetchKeys);
    if (!key || !await crypto.subtle.verify(algorithm, key, decode(signature), encoder.encode(header + "." + payload))
        || claims.exp <= Math.floor(Date.now() / 1000)) {
        throw new Error("Access assertion refused");
    }
    return claims;
}
