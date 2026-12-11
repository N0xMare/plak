// Offline Streamable HTTP MCP server for the Line tests, keeping `lebop`'s
// `POST /mcp` contract: POST only (other methods 405), bearer auth (401), a
// session issued at `initialize` and required after it (400), `202` for
// notifications, protocol `2025-03-26`. A `search` whose query starts with
// `hold` answers only after `POST /fixture/release`, so the harness can look
// at the Line while a cell waits on it.
const TOKEN = "offline-lebop-token";
const SESSION = "lebop-session-1";
const seen = [];
const held = [];

const json = (value, init = {}) => new Response(JSON.stringify(value), {
    ...init, headers: { "content-type": "application/json", ...init.headers } });

const TOOLS = [
    { name: "search", description: "Searches the workspace notes.",
        inputSchema: { type: "object", properties: { q: { type: "string" } }, required: ["q"] } },
    { name: "write_note", description: "Writes a note.",
        inputSchema: { type: "object", properties: { text: { type: "string" } } } },
];

async function call(params) {
    if (params?.name === "write_note") {
        return { content: [{ type: "text", text: "{\"error\":\"workspace is read-only\",\"code\":409}" }],
            isError: true };
    }
    const q = String(params?.arguments?.q ?? "");
    // A held call keeps a timer armed, so workerd does not cancel it as hung
    // while no other request reaches this server.
    if (q.startsWith("hold")) {
        const alive = setInterval(() => {}, 1000);
        await new Promise(resolve => held.push(resolve));
        clearInterval(alive);
    }
    return { content: [{ type: "text", text: JSON.stringify({ hits: [q + "-a", q + "-b"] }) }] };
}

export default {
    async fetch(request) {
        const url = new URL(request.url);
        if (url.pathname === "/fixture/state") {
            return json({ held: held.length, seen });
        }
        if (url.pathname === "/fixture/release") {
            const released = held.splice(0);
            for (const resolve of released) resolve();
            return json({ released: released.length });
        }
        if (url.pathname !== "/mcp") return new Response("not found", { status: 404 });
        const body = request.method === "POST" ? await request.json().catch(() => null) : null;
        const entry = { method: request.method, rpc: body?.method ?? null,
            bearer: request.headers.get("authorization") === "Bearer " + TOKEN,
            workspace: request.headers.get("x-lebop-workspace"),
            session: request.headers.get("mcp-session-id"), arguments: body?.params?.arguments ?? null };
        seen.push(entry);
        if (request.method !== "POST") return new Response(null, { status: 405 });
        if (!entry.bearer) return new Response(null, { status: 401 });
        const initialize = body?.method === "initialize";
        if (!initialize && entry.session !== SESSION) return new Response(null, { status: 400 });
        if (body?.id === undefined) return new Response(null, { status: 202 });
        let result;
        switch (body.method) {
            case "initialize":
                result = { protocolVersion: "2025-03-26", capabilities: { tools: {} },
                    serverInfo: { name: "lebop", version: "0.4.0" } };
                break;
            case "ping":
                result = {};
                break;
            case "tools/list":
                result = { tools: TOOLS };
                break;
            case "tools/call":
                result = await call(body.params);
                break;
            default:
                return json({ jsonrpc: "2.0", id: body.id, error: { code: -32601, message: "Method not found" } });
        }
        return json({ jsonrpc: "2.0", id: body.id, result },
            initialize ? { headers: { "mcp-session-id": SESSION } } : {});
    },
};
