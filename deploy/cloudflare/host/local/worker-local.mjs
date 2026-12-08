// The entry module of the self-hosted local host (local/plak-local.capnp): the
// Worker's Durable Object classes unchanged, with ingress authenticated by the
// local loopback authenticator instead of Cloudflare Access. The Cloudflare
// deployment's entry, worker.mjs, never imports this module or local-auth.mjs.
import { serveIngress } from "./src/ingress.mjs";
import { localAuth, localSignIn } from "./local-auth.mjs";

export * from "./worker.mjs";

export default {
    async fetch(request, env) {
        return await localSignIn(request, env) ?? await serveIngress(request, env, fetch, localAuth);
    },
};
