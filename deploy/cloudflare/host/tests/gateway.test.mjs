import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { createServer, request as httpRequest } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { Readable } from "node:stream";
import { setTimeout as pause } from "node:timers/promises";
import { promisify } from "node:util";
import test from "node:test";

import {
    abortGateway, gatewayChunk, gatewayHead, installGatewayBinding, prepareGateway,
} from "../gateway.mjs";
import { connectorOrigin } from "../connector-origin.mjs";

const CALLER = "plak-gateway-key";
const ERROR = "plak-gateway-error";
const ORIGIN = "http://gateway.invalid";
const encode = (value) => Buffer.from(JSON.stringify(value));
const exec = promisify(execFile);

function dial(origin, path, method, headers, body, signal) {
    return new Promise((resolve, reject) => {
        if (body !== undefined) headers = { ...headers, "content-length": body.length };
        const reply = httpRequest(origin + path, {
            method, headers, signal, agent: false, timeout: 25_000,
        }, (incoming) => {
            const stream = Readable.toWeb(incoming);
            resolve(new Response(stream, {
                status: incoming.statusCode,
                headers: Object.entries(incoming.headers),
            }));
        });
        reply.on("timeout", () => reply.destroy(new Error("fixture socket timed out")));
        reply.on("error", reject);
        reply.end(body);
    });
}

async function listen(server) {
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    return server.address().port;
}

async function until(attempt) {
    const deadline = Date.now() + 10_000;
    while (Date.now() < deadline) {
        if (await attempt()) return;
        await pause(25);
    }
    throw new Error("fixture did not reach its expected state");
}

async function readAll(exchange) {
    const chunks = [];
    for (let chunk; (chunk = await gatewayChunk(exchange)) !== null;) {
        chunks.push(chunk);
    }
    return Buffer.concat(chunks);
}

function relayBody(fact) {
    const body = Buffer.from("{}");
    const json = encode({
        operation: randomUUID(),
        attempt: 0,
        account: "anthropic",
        expected: {
            account_binding: fact.identity.account_binding,
            generation: fact.credential.generation,
        },
        method: "POST",
        url: "https://api.anthropic.com/v1/messages",
        headers: [
            ["content-type", Buffer.from("application/json").toString("base64")],
            ["x-api-key", null],
        ],
        body_len: body.length,
        limits: {
            head_timeout_ms: 5000,
            body_idle_timeout_ms: 20_000,
            max_response_bytes: 8000,
            max_chunk_bytes: 1000,
        },
        deadline_unix_ms: null,
    });
    const size = Buffer.alloc(4);
    size.writeUInt32BE(json.length);
    return Buffer.concat([size, json, body]);
}

function frames(bytes) {
    const result = [];
    while (bytes.length) {
        assert.ok(bytes.length >= 5, "truncated frame header");
        const end = 5 + bytes.readUInt32BE(1);
        assert.ok(end <= bytes.length, "truncated frame payload");
        result.push([bytes[0], bytes.subarray(5, end)]);
        bytes = bytes.subarray(end);
    }
    return result;
}

test("private gateway binding to the real loopback service", { timeout: 90_000 }, async (t) => {
    assert.ok(process.env.PLAK_TEST_BINARY, "a plak-gateway test-support build is required");
    const binary = resolve(process.env.PLAK_TEST_BINARY);
    const root = await mkdtemp(join(tmpdir(), "gw-vpc-"));
    const home = join(root, "home");
    const socket = join(root, "g.sock");
    const boundPort = join(root, "tcp-port");
    const state = join(root, "state");
    let processHandle;
    let upstreamResponse;
    let upstreamCalls = 0;
    const upstream = createServer((req, res) => {
        upstreamCalls += 1;
        req.resume();
        req.once("end", () => {
            upstreamResponse = res;
            res.setHeader("content-type", "text/event-stream");
            res.write("data: first\n\n");
        });
    });
    try {
        const upstreamPort = await listen(upstream);
        for (const invalid of [0, 65536, "unix:/socket", "https://elsewhere.invalid"]) {
            assert.throws(() => connectorOrigin(invalid));
        }
        const env = {
            PATH: process.env.PATH,
            HOME: root,
            PLAK_HOME: home,
            XDG_STATE_HOME: state,
            ANTHROPIC_API_KEY: "synthetic-fixture",
            PLAK_TEST_GATEWAY_ANTHROPIC_PORT: String(upstreamPort),
            PLAK_TEST_GATEWAY_BOUND_PORT_FILE: boundPort,
        };
        const cli = async (...args) => {
            try {
                return (await exec(binary, args, { cwd: root, env, timeout: 20_000 })).stdout;
            } catch {
                // Caller issuance can put a key in stdout; never print it.
                throw new Error("gateway fixture command failed");
            }
        };
        await mkdir(home, { mode: 0o700 });
        await writeFile(join(home, "gateway.toml"),
            `socket = "${socket}"\nlisten_tcp = "127.0.0.1:0"\n`, { mode: 0o600 });
        processHandle = spawn(binary, ["gateway", "serve"], { cwd: root, env, stdio: "ignore" });
        const exited = once(processHandle, "exit");

        const factsBody = encode({ accounts: ["anthropic"] });
        const json = { "content-type": "application/json" };
        let connector;
        await until(async () => {
            assert.equal(processHandle.exitCode, null, "gateway exited during startup");
            const port = await readFile(boundPort, "utf8").catch(error => {
                if (error.code === "ENOENT") return "";
                throw error;
            });
            if (!/^\d+\n$/u.test(port)) return false;
            connector = connectorOrigin(Number(port));
            const res = await dial(connector, "/v2/facts", "POST", json, factsBody).catch(() => null);
            if (!res) return false;
            await res.arrayBuffer();
            return res.status === 401;
        });
        const mint = async (id, source) => {
            const out = join(root, id);
            await cli("gateway", "caller", "add", id, "--source", source,
                "--relay", "anthropic", "--key-out", out);
            return readFile(out, "utf8");
        };
        const key = await mint("bound-caller", "127.0.0.1/32");
        const blocked = await mint("blocked-caller", "192.0.2.0/24");

        const publicFetch = t.mock.method(globalThis, "fetch", async () => {
            throw new Error("unexpected public Fetch");
        });
        let submissions = 0;
        let redirect = false;
        installGatewayBinding({
            async fetch(req) {
                submissions += 1;
                assert.equal(new URL(req.url).origin, ORIGIN);
                assert.equal(req.redirect, "manual");
                assert.equal(req.cache, "no-store");
                if (redirect) return Response.redirect("https://elsewhere.invalid/");
                const body = req.body ? Buffer.from(await req.arrayBuffer()) : undefined;
                return dial(connector, new URL(req.url).pathname, req.method,
                    Object.fromEntries(req.headers), body, req.signal);
            },
        });
        assert.throws(() => installGatewayBinding({ fetch() {} }), /invalid gateway binding/);
        const prepare = (method, url, fields, body = Buffer.alloc(0)) =>
            prepareGateway(method, url, Object.entries(fields), body);
        const post = (path, payload, caller = key, contentType = "application/json") =>
            prepare("POST", ORIGIN + path, { [CALLER]: caller, "content-type": contentType }, payload);
        const refusal = async (exchange, status, code) => {
            const [actual, headers] = await gatewayHead(exchange);
            assert.equal(actual, status);
            assert.equal(new Headers(headers).get(ERROR), code);
            await readAll(exchange);
        };
        for (const [method, url, fields] of [
            ["GET", "https://elsewhere.invalid/versions", { [CALLER]: key }],
            ["GET", ORIGIN + "/versions?another=destination", { [CALLER]: key }],
            ["GET", ORIGIN + "/versions", {}],
            ["POST", ORIGIN + "/v2/facts\n", { [CALLER]: key }],
            ["POST", ORIGIN + "/v2/reserve", { [CALLER]: key }],
            ["POST", ORIGIN + "/v3/facts", { [CALLER]: key, "plak-gateway-transmission": "invalid" }],
            ["POST", ORIGIN + "/v3/relay", { [CALLER]: key, prefer: "wait=0" }],
            ["POST", ORIGIN + "/v3/attach", { [CALLER]: key, prefer: "wait=1" }],
            ["POST", ORIGIN + "/v2/facts", { [CALLER]: key, "x-forwarded-for": "127.0.0.1" }],
            ["POST", ORIGIN + "/v2/facts", { [CALLER]: key, "plak-gateway-label": "tree:t/agent:root" }],
        ]) {
            assert.throws(() => prepare(method, url, fields), /invalid gateway/);
        }
        assert.equal(submissions, 0);

        const discovery = prepare("GET", ORIGIN + "/versions", { [CALLER]: key });
        assert.equal((await gatewayHead(discovery))[0], 200);
        assert.deepEqual(JSON.parse(await readAll(discovery)).versions, [2, 3]);
        await refusal(post("/v3/attach", encode({})), 403, "scope_denied");
        await refusal(post("/v2/facts", factsBody, "not-a-key"), 401, "unauthenticated");
        await refusal(post("/v2/facts", factsBody, blocked), 401, "unauthenticated");
        const spoofed = await dial(connector, "/v2/facts", "POST",
            { ...json, [CALLER]: blocked, "x-forwarded-for": "192.0.2.1" }, factsBody);
        assert.equal(spoofed.status, 401);
        await spoofed.arrayBuffer();
        await refusal(post("/v2/facts", encode({ accounts: ["openai"] })), 403, "scope_denied");
        const admin = post("/v2/admin", encode({ request: "drain" }));
        assert.equal((await gatewayHead(admin))[0], 200);
        assert.deepEqual(JSON.parse(await readAll(admin)), {
            response: "refused", refusal: { reason: "local_admin_required" },
        });

        redirect = true;
        const start = submissions;
        const redirected = post("/v2/facts", factsBody);
        assert.equal((await gatewayHead(redirected))[0], 302);
        await assert.rejects(gatewayHead(redirected));
        abortGateway(redirected);
        assert.equal(submissions, start + 1);
        redirect = false;

        const facts = post("/v2/facts", factsBody);
        assert.equal((await gatewayHead(facts))[0], 200);
        // Carry the u64 fence as JSON digits; a JS number can round it.
        const [fact] = JSON.parse(await readAll(facts), (name, value, context) =>
            name === "generation" ? JSON.rawJSON(context.source) : value).facts;
        assert.equal(fact.account, "anthropic");
        const label = "tree:3f2a9c10-0000-4000-8000-000000000000/agent:c1";
        const relay = prepare("POST", ORIGIN + "/v2/relay", { [CALLER]: key,
            "content-type": "application/vnd.plak.relay", "plak-gateway-label": label }, relayBody(fact));
        const [status, headers] = await gatewayHead(relay);
        assert.equal(status, 200, new Headers(headers).get(ERROR) ?? "relay status");
        assert.match(new Headers(headers).get("content-type"), /relay/u);
        let prefix = Buffer.alloc(0);
        while (!prefix.includes("data: first\n\n")) {
            const chunk = await gatewayChunk(relay);
            assert.notEqual(chunk, null, "the relay ended before the first SSE event");
            prefix = Buffer.concat([prefix, chunk]);
        }
        assert.equal(upstreamCalls, 1);

        await cli("gateway", "drain");
        await until(async () => {
            const duringDrain = post("/v2/facts", factsBody);
            try {
                const [, headers] = await gatewayHead(duringDrain);
                return new Headers(headers).get(ERROR) === "busy";
            } catch {
                return true;
            } finally {
                abortGateway(duringDrain);
            }
        });
        assert.equal(processHandle.exitCode, null, "drain abandoned the admitted stream");
        upstreamResponse.end("data: last\n\n");
        const records = frames(Buffer.concat([prefix, await readAll(relay)]));
        assert.equal(records[0][0], 1);
        assert.equal(records.at(-1)[0], 4);
        assert.deepEqual(JSON.parse(records.at(-1)[1]), { outcome: "complete" });
        assert.equal(Buffer.concat(records.filter(([type]) => type === 2)
            .map(([, payload]) => payload.subarray(16))).toString(), "data: first\n\ndata: last\n\n");
        assert.equal(upstreamCalls, 1);
        assert.deepEqual(await exited, [0, null]);
        const audited = (await cli("gateway", "audit")).trim().split("\n").map(line => JSON.parse(line));
        assert.equal(audited.find(record => record.verb === "relay")?.label, label);
        const stopped = submissions;
        const offline = post("/v2/facts", factsBody);
        await assert.rejects(gatewayHead(offline));
        abortGateway(offline);
        assert.equal(submissions, stopped + 1);
        assert.equal(publicFetch.mock.callCount(), 0);
    } finally {
        if (processHandle && processHandle.exitCode === null && processHandle.signalCode === null) {
            const exited = once(processHandle, "exit");
            processHandle.kill("SIGKILL");
            await exited;
        }
        upstream.closeAllConnections();
        await promisify(upstream.close.bind(upstream))();
        await rm(root, { force: true, recursive: true });
    }
});
