import worker, { RunnerLink as Link } from "./worker.mjs";

let incarnation = 0;

export class RunnerLink extends Link {
    constructor(ctx, env) {
        super(ctx, { ...env, HOSTED_TTL_MS: "3000", MAX_CHANNELS: "2", LINK_POLICY: JSON.stringify({ [env.ROUTE]: {
            host: "test-host", runner: "test-runner", audience: "test-audience", generation: 2, hosted: true } }) });
        this.incarnation = ++incarnation;
    }

    fetch(request) {
        if (new URL(request.url).pathname === "/inspect") {
            return Response.json({
                incarnation: this.incarnation,
                probes: this.ctx.getWebSockets().filter(socket => this.live(socket))
                    .map(socket => this.ctx.getWebSocketAutoResponseTimestamp(socket)?.getTime() ?? null),
            });
        }
        return super.fetch(request);
    }

}

export default {
    async fetch(request, env) {
        const url = new URL(request.url);
        const [,, deployment, machine] = url.pathname.split("/");
        if (url.searchParams.has("inspect")) {
            return env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine))
                .fetch("https://test.invalid/inspect");
        }
        if (url.searchParams.has("hosted-status")) {
            // The hosted Worker's presence probe over the same binding.
            const headers = { "plak-link-hosted": url.searchParams.get("hosted-status")
                || JSON.stringify({ route: url.pathname }) };
            if (url.searchParams.has("upgrade")) headers.upgrade = "websocket";
            return env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine))
                .fetch("https://runner-link.invalid/hosted-status", { method: request.method, headers });
        }
        if (url.searchParams.has("hosted-try")) {
            // One hosted leg through the binding: its status, and the body of a refusal.
            const reply = await env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine))
                .fetch("https://runner-link.invalid/hosted", { headers: {
                    upgrade: "websocket", "plak-link-hosted": JSON.stringify({ route: url.pathname }) } });
            if (reply.webSocket) {
                reply.webSocket.accept();
                reply.webSocket.close(1000);
                return Response.json({ status: reply.status });
            }
            return Response.json({ status: reply.status, body: await reply.json().catch(() => null) });
        }
        if (url.searchParams.has("hosted")) {
            // The hosted Worker's cross-script binding path, which never
            // passes through Access ingress.
            return env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine))
                .fetch("https://runner-link.invalid/hosted", { headers: {
                    upgrade: "websocket", "plak-link-hosted": JSON.stringify({ route: url.pathname }) } });
        }
        const headers = new Headers(request.headers);
        if (url.searchParams.has("channel")) headers.set("plak-runner-channel", url.searchParams.get("channel"));
        if (url.searchParams.has("channels")) headers.set("plak-runner-channels", url.searchParams.get("channels"));
        headers.set("plak-runner-role", url.searchParams.get("role") ?? "");
        headers.set("cf-access-jwt-assertion", url.searchParams.get("assertion") ?? "");
        if (request.method === "POST") headers.set("plak-runner-reset", "1");
        const generation = Number(url.searchParams.get("generation") ?? 1);
        url.search = "";
        const rule = { host: "test-host", runner: "test-runner", audience: "test-audience", generation, hosted: true };
        return worker.fetch(new Request(url, { method: request.method, headers }), {
            RUNNER_LINK: env.RUNNER_LINK,
            ACCESS_ISSUER: "https://fixture.cloudflareaccess.com",
            LINK_POLICY: JSON.stringify({ [env.ROUTE]: rule }),
        });
    },
};
