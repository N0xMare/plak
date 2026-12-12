// Test control for the CLI stage (tests/cli.capnp): `POST /start` connects
// the fake runner to the relay, `GET /report` returns what it saw and ran,
// and `POST /gateway/fixture-*` sets the fixture gateway's switches.
export default {
    async fetch(request, env) {
        const fake = env.FAKE_RUNNER.getByName("machine");
        const path = new URL(request.url).pathname;
        if (request.method === "POST" && path === "/start") return Response.json(await fake.start());
        if (request.method === "GET" && path === "/report") return Response.json(await fake.report());
        if (request.method === "POST" && path.startsWith("/gateway/fixture-")) {
            const url = new URL(request.url);
            return env.GATEWAY.fetch("http://gateway.invalid" + path.slice("/gateway".length) + url.search,
                { method: "POST", headers: { "plak-gateway-key": "offline-line-gateway" } });
        }
        return new Response(null, { status: 404 });
    },
};
