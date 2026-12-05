import worker, { RunnerLink as Link } from "./worker.mjs";

let incarnation = 0;

export class RunnerLink extends Link {
    constructor(ctx) {
        super(ctx);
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
    fetch(request, env) {
        const url = new URL(request.url);
        const [,, deployment, machine] = url.pathname.split("/");
        if (url.searchParams.has("inspect")) {
            return env.RUNNER_LINK.get(env.RUNNER_LINK.idFromName(deployment + "/" + machine))
                .fetch("https://test.invalid/inspect");
        }
        const headers = new Headers(request.headers);
        headers.set("plak-runner-role", url.searchParams.get("role") ?? "");
        headers.set("cf-access-jwt-assertion", url.searchParams.get("assertion") ?? "");
        if (url.searchParams.has("qualify")) headers.set("plak-runner-qualify", "1");
        if (request.method === "POST") headers.set("plak-runner-reset", "1");
        const generation = Number(url.searchParams.get("generation") ?? 1);
        url.search = "";
        const rule = { host: "test-host", runner: "test-runner", audience: "test-audience", generation };
        return worker.fetch(new Request(url, { method: request.method, headers }), {
            RUNNER_LINK: env.RUNNER_LINK,
            ACCESS_ISSUER: "https://fixture.cloudflareaccess.com",
            LINK_POLICY: JSON.stringify({ [env.ROUTE]: rule }),
        });
    },
};
