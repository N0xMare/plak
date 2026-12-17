// Test control for the CLI stage (tests/cli.capnp): `POST /start` connects
// the fake runner to the relay, `GET /report` returns what it saw and ran,
// `POST /listing` scripts its directory listing, `POST /arm?mode=` arms one
// of its modes,
// and `POST /gateway/fixture-*` sets the fixture gateway's switches.
export default {
    async fetch(request, env) {
        const fake = env.FAKE_RUNNER.getByName("machine");
        const path = new URL(request.url).pathname;
        if (request.method === "POST" && path === "/start") return Response.json(await fake.start());
        if (request.method === "GET" && path === "/report") return Response.json(await fake.report());
        // The fake runner advertises the directory listing and answers it so.
        if (request.method === "POST" && path === "/listing") {
            await fake.advertise(["workspace-verbs", "workspace-directories"]);
            await fake.script(await request.json());
            return new Response(null, { status: 204 });
        }
        if (request.method === "POST" && path === "/arm") {
            await fake.arm(new URL(request.url).searchParams.get("mode"));
            return new Response(null, { status: 204 });
        }
        if (request.method === "POST" && path.startsWith("/gateway/fixture-")) {
            const url = new URL(request.url);
            return env.GATEWAY.fetch("http://gateway.invalid" + path.slice("/gateway".length) + url.search,
                { method: "POST", headers: { "plak-gateway-key": "offline-line-gateway" } });
        }
        return new Response(null, { status: 404 });
    },
};
