import { DurableObject } from "cloudflare:workers";
import { check, fixtures, testIngress } from "./ingress.mjs";

export class TestHome extends DurableObject {
    #ticket;
    #identity;

    openWire(identity) {
        this.#identity = identity;
        this.#ticket = crypto.randomUUID();
        return { kind: "upgrade", ticket: this.#ticket };
    }

    async fetch(request) {
        check(request.headers.get("upgrade") === "websocket", "private upgrade");
        check(!request.headers.has("cf-access-jwt-assertion") && !request.headers.has("plak-principal"),
            "private request carries no identity headers");
        check(this.#ticket && new URL(request.url).pathname === "/wire/" + this.#ticket, "valid ticket");
        this.#ticket = undefined;
        const [client, server] = Object.values(new WebSocketPair());
        this.ctx.acceptWebSocket(server);
        server.send(JSON.stringify(this.#identity));
        return new Response(null, { status: 101, webSocket: client });
    }

    async admin(identity, operation, body) {
        return Response.json({ identity, operation, body: await new Response(body).text() });
    }

    gatewayStatus(identity) {
        return Response.json({ gateway: "reachable", principal: identity.principal, refreshed: false });
    }

    refreshGatewayStatus(identity) {
        return Response.json({ gateway: "reachable", principal: identity.principal, refreshed: true });
    }

    gatewayAccounts(identity) {
        return Response.json({ gateway: "reachable", accounts: [], principal: identity.principal });
    }

    gatewayAccount(identity, account, refresh) {
        if (account === "grok") return Response.json({ error: "unknown_account", checked_at: 1 }, { status: 404 });
        return Response.json({ account: { account }, checked_at: 1, principal: identity.principal, refresh });
    }

    browserSettings(identity) {
        return Response.json({ revision: "7", document: { principals: [identity.principal] } },
            { headers: { etag: '"7"' } });
    }

    async putBrowserSettings(identity, expectedRevision, body) {
        const text = await new Response(body).text();
        return Response.json({ revision: "8", document: { principal: identity.principal, expectedRevision, text } },
            { headers: { etag: '"8"' } });
    }

    runnersStatus(identity) {
        return Response.json({ checked_at: 1, runners: [], principal: identity.principal });
    }

    machines(identity) {
        return Response.json({ checked_at: 1, machines: [], principal: identity.principal });
    }

    machine(identity, runner) {
        if (runner === "gone") return new Response(null, { status: 404 });
        return Response.json({ name: runner, principal: identity.principal });
    }

    async runnerDirectories(identity, runner, body) {
        if (runner === "gone") return new Response(null, { status: 404 });
        return Response.json({ runner, roots: [], entries: [], truncated: false, unsupported: true,
            principal: identity.principal, body: await new Response(body).text() });
    }

    async sessionRead(identity, session, route, body) {
        const text = await new Response(body).text();
        if (session === "gone") return Response.json({ error: "unknown_session" }, { status: 404 });
        if (session === "moved") return Response.json({ error: "content_changed" }, { status: 409 });
        if (session === "leaky") return Response.json({ error: "refused" }, { status: 403 });
        return Response.json({ session, route, principal: identity.principal, body: text });
    }

    webSocketClose(socket, code, reason) {
        socket.close(code, reason);
    }
}

export const ingress = {
    async test(_ctrl, env) {
        await testIngress();
        const { browser, admin, human, service, exp, send, origin } = await fixtures();
        const upgrade = await send("/wire", browser, { headers: { upgrade: "websocket", origin } }, env);
        check(upgrade.status === 101 && upgrade.webSocket, "WebSocket from private Home fetch");
        const socket = upgrade.webSocket;
        const identity = new Promise(resolve => socket.addEventListener("message", event => resolve(JSON.parse(event.data))));
        socket.accept();
        const received = await identity;
        check(received.principal === human.email && received.exp === exp, "signed identity crossed RPC");
        const closed = new Promise(resolve => socket.addEventListener("close", resolve));
        socket.close(1000);
        check((await closed).code === 1000, "WebSocket close handshake completed");
        const status = await send("/api/gateway/status", browser, {}, env);
        check(status.status === 200 && (await status.json()).principal === human.email,
            "gateway status Response crossed RPC");
        const statusRefresh = await send("/api/gateway/status", browser, { method: "POST", headers: { origin } }, env);
        const statusRefreshBody = await statusRefresh.json();
        check(statusRefresh.status === 200 && statusRefreshBody.principal === human.email && statusRefreshBody.refreshed === true,
            "gateway status POST refresh crossed RPC");
        check((await send("/api/gateway/status", browser, { method: "POST" }, env)).status === 403,
            "gateway status POST needs Origin");
        check((await send("/api/gateway/status", null, {}, env)).status === 403, "gateway status needs Access");
        const accounts = await send("/api/gateway/accounts", browser, {}, env);
        check(accounts.status === 200 && (await accounts.json()).principal === human.email,
            "account list Response crossed RPC");
        check((await send("/api/gateway/accounts", browser, { method: "POST", headers: { origin } }, env)).status === 405,
            "the account list is read-only");
        for (const [name, init, refresh] of [
            ["claude", {}, false],
            ["claude/work", {}, false],
            ["claude", { method: "POST", headers: { origin } }, true],
            ["claude/work", { method: "POST", headers: { origin } }, true],
        ]) {
            const account = await send("/api/gateway/account/" + name, browser, init, env);
            const body = await account.json();
            check(account.status === 200 && body.account.account === name && body.principal === human.email
                && body.refresh === refresh, "account " + name + " crossed RPC, refresh " + refresh, body);
        }
        const unknown = await send("/api/gateway/account/grok", browser, {}, env);
        check(unknown.status === 404 && (await unknown.json()).error === "unknown_account",
            "an unknown account's 404 body crossed RPC");
        check((await send("/api/gateway/account/claude/work", browser, { method: "POST" }, env)).status === 403,
            "an account refresh needs Origin");
        check((await send("/api/gateway/account/claude?x=1", browser, {}, env)).status === 403,
            "an account takes no query");
        check((await send("/api/gateway/account/Claude", browser, {}, env)).status === 404,
            "a name outside the account grammar is not found");
        check((await send("/api/gateway/account/claude", null, {}, env)).status === 403, "an account needs Access");
        const read = await send("/api/settings", browser, {}, env);
        check(read.status === 200 && read.headers.get("etag") === '"7"'
            && (await read.json()).document.principals[0] === human.email, "settings Response crossed RPC");
        const body = JSON.stringify({ principals: [human.email], subagents: true });
        const write = await send("/api/settings", browser, { method: "PUT", body,
            headers: { origin, "if-match": '"7"' } }, env);
        check(write.status === 200 && write.headers.get("etag") === '"8"', "settings write crossed RPC");
        const saved = (await write.json()).document;
        check(saved.principal === human.email && saved.expectedRevision === "7" && saved.text === body,
            "settings body stream and CAS crossed RPC");
        check((await send("/api/settings", browser, { method: "PUT", body, headers: { "if-match": '"7"' } }, env))
            .status === 403, "settings write needs Origin");
        const runners = await send("/api/runners/status", browser, {}, env);
        check(runners.status === 200 && (await runners.json()).principal === human.email,
            "runner status Response crossed RPC");
        const machines = await send("/api/machines", browser, {}, env);
        check(machines.status === 200 && (await machines.json()).principal === human.email,
            "every machine's readings crossed RPC");
        const machine = await send("/api/machines/mac", browser, {}, env);
        const named = await machine.json();
        check(machine.status === 200 && named.name === "mac" && named.principal === human.email,
            "one machine's readings crossed RPC", named);
        check((await send("/api/machines/gone", browser, {}, env)).status === 404, "an unknown machine's 404 crossed RPC");
        check((await send("/api/machines/mac", browser, { method: "POST", headers: { origin } }, env)).status === 405,
            "machine readings are read-only");
        check((await send("/api/machines", null, {}, env)).status === 403, "machine readings need Access");
        const picker = JSON.stringify({ query: "plak" });
        const listing = await send("/api/runners/mac/dirs", browser, { method: "POST", body: picker,
            headers: { origin } }, env);
        const listed = await listing.json();
        check(listing.status === 200 && listed.runner === "mac" && listed.unsupported === true
            && listed.principal === human.email && listed.body === picker,
        "the directory listing and its body stream crossed RPC", listed);
        check((await send("/api/runners/gone/dirs", browser, { method: "POST", body: picker,
            headers: { origin } }, env)).status === 404, "an unpaired runner's 404 crossed RPC");
        check((await send("/api/runners/mac/dirs", browser, { method: "POST", body: picker }, env)).status === 403,
            "a directory listing needs Origin");
        check((await send("/api/runners/mac/dirs", browser, {}, env)).status === 405, "a directory listing is POST only");
        // Session reads: POST with Origin, no query, Access; Home answers JSON.
        const sessionBody = JSON.stringify({ path: ".", node: "c1" });
        const post = (path, headers = { origin }, token = browser, body = sessionBody) =>
            send(path, token, { method: "POST", body, headers }, env);
        const session = "00000000-0000-4000-8000-000000000001";
        for (const route of ["files/list", "files/read", "files/search", "changes/status", "changes/diff",
            "processes"]) {
            const answer = await post("/api/sessions/" + session + "/" + route);
            const echoed = await answer.json();
            check(answer.status === 200 && answer.headers.get("content-type") === "application/json"
                && echoed.session === session && echoed.route === route && echoed.principal === human.email
                && echoed.body === sessionBody, "session read " + route + " crossed RPC", echoed);
        }
        const gone = await post("/api/sessions/gone/files/list");
        check(gone.status === 404 && (await gone.json()).error === "unknown_session",
            "an unknown session's refusal body crossed RPC");
        const moved = await post("/api/sessions/moved/files/read");
        check(moved.status === 409 && (await moved.json()).error === "content_changed",
            "a changed file's refusal body crossed RPC");
        check((await post("/api/sessions/leaky/files/list")).status === 503,
            "a Home status the route may not answer is a 503, never a sign-in 403");
        const files = "/api/sessions/" + session + "/files/list";
        check((await post(files, {})).status === 403, "a session read needs Origin");
        check((await post(files, { origin: "https://evil.invalid" })).status === 403, "a session read needs its own Origin");
        check((await post(files + "?path=.git")).status === 403, "a session read takes no query");
        check((await post(files, { origin }, null)).status === 403, "a session read needs Access");
        for (const method of ["GET", "PUT", "DELETE"]) {
            const refused = await send(files, browser, { method, headers: { origin } }, env);
            check(refused.status === 405 && refused.headers.get("allow") === "POST", "a session read is POST only: " + method);
        }
        for (const path of ["/api/sessions/" + session + "/files/write", "/api/sessions/" + session + "/files",
            "/api/sessions/%2e%2e/files/list", "/api/sessions/" + session + "/files/list/x"]) {
            check((await send(path, browser, {}, env)).status === 404, "no such session read: " + path);
        }
        const reply = await send("/admin/settings", admin, { method: "PUT", body: "{}", headers: { "if-match": '"7"' } }, env);
        check(reply.status === 200, "admin stream and response crossed RPC");
        const data = await reply.json();
        check(data.identity.principal === service.common_name && data.identity.exp === exp
            && data.operation.expectedRevision === "7" && data.body === "{}", "typed owner CAS");
    },
};
