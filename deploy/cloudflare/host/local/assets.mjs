// The local web build behind the Worker's ingress: files from the read-only
// `web` disk with their content types, and the app's index.html for a client
// route such as /s/<session>, as the Cloudflare assets binding's
// single-page-application fallback does. Ingress authenticates first.
const types = {
    css: "text/css; charset=utf-8",
    html: "text/html; charset=utf-8",
    ico: "image/x-icon",
    js: "text/javascript; charset=utf-8",
    json: "application/json",
    map: "application/json",
    mjs: "text/javascript; charset=utf-8",
    png: "image/png",
    svg: "image/svg+xml",
    txt: "text/plain; charset=utf-8",
    wasm: "application/wasm",
    webmanifest: "application/manifest+json",
    woff2: "font/woff2",
};

async function file(env, path, method) {
    const response = await env.WEB.fetch(new Request("http://web" + path, { method }));
    if (response.status !== 200) {
        await response.body?.cancel();
        return null;
    }
    const extension = /\.([a-z0-9]+)$/i.exec(path)?.[1]?.toLowerCase();
    const headers = new Headers({ "content-type": types[extension] ?? "application/octet-stream" });
    for (const name of ["content-length", "etag", "last-modified"]) {
        if (response.headers.has(name)) headers.set(name, response.headers.get(name));
    }
    return new Response(method === "HEAD" ? null : response.body, { headers });
}

export default {
    async fetch(request, env) {
        const { method } = request;
        if (method !== "GET" && method !== "HEAD") return new Response(null, { status: 405 });
        const path = new URL(request.url).pathname;
        if (path.split("/").some(part => part === "..")) return new Response(null, { status: 404 });
        // Only a path with a file extension names an asset file; any other
        // path, a directory included, is a client route and gets index.html,
        // never the disk service's directory listing.
        if (/\.[a-z0-9]+$/i.test(path)) return await file(env, path, method) ?? new Response(null, { status: 404 });
        return await file(env, "/index.html", method) ?? new Response(null, { status: 404 });
    },
};
