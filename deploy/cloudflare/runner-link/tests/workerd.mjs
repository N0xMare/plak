import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { generateKeyPairSync, sign } from "node:crypto";
import { copyFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { get } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const [workerd] = process.argv.slice(2);
const tmp = await mkdtemp(join(tmpdir(), "runner-link-"));
const route = "/v1/test/" + "a".repeat(64) + "/00000000-0000-4000-8000-000000000001";
const key = generateKeyPairSync("rsa", { modulusLength: 2048 });
const jwk = { ...key.publicKey.export({ format: "jwk" }), kid: "fixture", alg: "RS256" };
const sockets = [];
const tasks = new AbortController();
let child;
let exited;

function assertion(role, opts = {}, jose = {}) {
    const b64 = value => Buffer.from(JSON.stringify(value)).toString("base64url");
    const now = Math.floor(Date.now() / 1000);
    const claims = {
        iss: "https://fixture.cloudflareaccess.com", aud: ["test-audience"],
        type: "app", common_name: "test-" + role, exp: now + 120, iat: now, ...opts,
    };
    const body = b64({ alg: "RS256", kid: "fixture", ...jose }) + "." + b64(claims);
    return body + "." + sign("RSA-SHA256", Buffer.from(body), key.privateKey).toString("base64url");
}

function event(source, name) {
    return new Promise((resolve, reject) => {
        const cleanup = () => {
            clearTimeout(timer);
            source.removeEventListener(name, receive);
            source.removeEventListener("error", failed);
        };
        const receive = event => { cleanup(); resolve(event); };
        const failed = () => { cleanup(); reject(new Error("socket failed waiting for " + name)); };
        const timer = setTimeout(failed, 15_000);
        source.addEventListener(name, receive, { once: true });
        if (name !== "error") source.addEventListener("error", failed, { once: true });
    });
}

async function run(port) {
    const base = "127.0.0.1:" + port;
    const connect = (role, generation = 1, auth = assertion(role), path = route, channel = undefined,
        channels = undefined) => {
        const socket = new WebSocket("ws://" + base + path + "?" + new URLSearchParams({ role, generation,
            assertion: auth, ...(channel ? { channel } : {}), ...(channels ? { channels } : {}) }));
        socket.binaryType = "arraybuffer";
        sockets.push(socket);
        return socket;
    };
    const inspect = async () => (await fetch("http://" + base + route + "?inspect")).json();
    const hostedStatus = (hosted = "", extra = {}, init = {}) => fetch("http://" + base + route + "?" +
        new URLSearchParams({ "hosted-status": hosted, ...extra }), init);
    const presence = async () => {
        const reply = await hostedStatus();
        assert.equal(reply.status, 200);
        const body = await reply.json();
        assert.deepEqual(Object.keys(body).sort(), ["cap", "channels", "checked_at", "load", "online"]);
        assert.ok(Number.isSafeInteger(body.checked_at) && Math.abs(body.checked_at - Date.now()) < 60_000);
        assert.equal(body.cap === null, body.online !== true, "a cap is reported exactly for a live runner");
        return { online: body.online, channels: body.channels };
    };
    const settle = async (expected, what) => {
        let seen;
        for (let n = 0; n < 60; n++) {
            seen = await presence();
            if (seen.online === expected.online && seen.channels === expected.channels) return;
            await delay(50);
        }
        assert.deepEqual(seen, expected, what);
    };
    const reset = async (generation, auth = assertion("host")) => fetch("http://" + base + route + "?" +
        new URLSearchParams({ role: "host", generation, assertion: auth }), { method: "POST" });
    const pair = async (generation = 1, runnerAuth, channels) => {
        const runner = connect("runner", generation, runnerAuth, route, undefined, channels);
        await event(runner, "open");
        const waiting = event(runner, "message");
        const host = connect("host", generation);
        const ready = await Promise.all([waiting, event(host, "message")])
            .catch(error => { throw new Error("pair did not become ready", { cause: error }); });
        assert.deepEqual(ready.map(message => message.data), ["edge-ready-v1", "edge-ready-v1"]);
        return [host, runner];
    };
    const probe = async socket => {
        const reply = event(socket, "message");
        socket.send("edge-probe-v1");
        assert.equal((await reply.catch(error => { throw new Error("probe did not get an auto-response", { cause: error }); })).data, "edge-idle-v1");
    };
    const forward = async (sender, receiver, bytes) => {
        const delivered = event(receiver, "message");
        sender.send(bytes);
        const chunk = Buffer.from((await delivered.catch(error => { throw new Error("relay did not forward data", { cause: error }); })).data);
        assert.deepEqual(chunk.subarray(36), bytes);
        const credit = event(sender, "message");
        receiver.send("edge-read-v1:" + chunk.subarray(0, 36).toString());
        assert.equal((await credit.catch(error => { throw new Error("relay did not return credit", { cause: error }); })).data, "edge-credit-v1");
    };

    await event(connect("host", 1, assertion("runner")), "error");
    await event(connect("host", 1, assertion("host", { aud: ["wrong"] })), "error");
    await event(connect("host", 1, assertion("host", { aud: "wrong" })), "error");
    await event(connect("host", 1, assertion("host", {}, { crit: ["exp"] })), "error");
    await event(connect("host", 1, assertion("host", { nbf: Math.floor(Date.now() / 1000) + 90 })), "error");
    await event(connect("host", 1, assertion("host"), route.replace("test/", "other/")), "error");
    assert.equal((await reset(1, assertion("runner"))).status, 403);

    // Hosted presence: only the hosted binding path answers, never ingress.
    assert.deepEqual(await presence(), { online: false, channels: 0 }, "no runner leg yet");
    assert.equal((await fetch("http://" + base + "/hosted-status")).status, 404, "public ingress has no presence route");
    assert.equal((await fetch("http://" + base + route + "/hosted-status")).status, 404, "no presence under a route");
    assert.equal((await fetch("http://" + base + route + "?" + new URLSearchParams({
        role: "host", assertion: assertion("host") }))).status, 404, "a plain GET is not a presence read");
    assert.equal((await hostedStatus(JSON.stringify({ route: route.replace("test/", "other/") }))).status, 403,
        "an unknown route is refused");
    assert.equal((await hostedStatus("not json")).status, 403, "a malformed hosted header is refused");
    assert.equal((await hostedStatus("", { upgrade: 1 })).status, 403, "presence is not an upgrade");
    assert.equal((await hostedStatus("", {}, { method: "POST" })).status, 403, "presence is read-only");

    // Access signs a single audience as a string.
    // A string audience and an `nbf` inside the clock leeway are accepted.
    let [host, runner] = await pair(1, assertion("runner", { aud: "test-audience", nbf: Math.floor(Date.now() / 1000) + 10 }));
    // Inspection, pairing and qualification use the same no-replace hint.
    const busy = await new Promise((resolve, reject) => {
        const request = get("http://" + base + route + "?" +
            new URLSearchParams({ role: "host", assertion: assertion("host") }), {
            headers: {
                Connection: "Upgrade", Upgrade: "websocket", "Sec-WebSocket-Version": "13",
                "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==", "Plak-Runner-No-Replace": "1",
            },
        }, response => {
            response.resume();
            resolve(response.statusCode);
        });
        request.once("upgrade", (_, socket) => {
            socket.destroy();
            reject(new Error("no-replace attempt displaced the active pair"));
        });
        request.once("error", reject);
        request.setTimeout(15_000, () => request.destroy(new Error("no-replace request timed out")));
    });
    assert.equal(busy, 409);
    await forward(host, runner, Buffer.from([0]));
    await Promise.all([probe(host), probe(runner)]);
    const before = await inspect();
    assert.equal(before.probes.length, 2);
    assert.ok(before.probes.every(Number.isSafeInteger));
    // Probes do not wake the object; each subsequent byte exchange does.
    // Increase the quiet window between checks to allow for delayed eviction.
    let after = before;
    for (const quiet of [2_000, 4_000, 8_000, 12_000, 16_000]) {
        await delay(quiet);
        await probe(host);
        await forward(host, runner, Buffer.from([1, 2, 3]));
        after = await inspect();
        if (after.incarnation > before.incarnation) break;
    }
    assert.ok(after.incarnation > before.incarnation, "the object did not hibernate");

    const superseded = [event(host, "close"), event(runner, "close")];
    const replacement = connect("host");
    const replacementReady = event(replacement, "message");
    await event(replacement, "open");
    await Promise.all(superseded);
    const freshRunner = connect("runner");
    const freshReady = await Promise.all([replacementReady, event(freshRunner, "message")]);
    assert.deepEqual(freshReady.map(message => message.data), ["edge-ready-v1", "edge-ready-v1"]);
    [host, runner] = [replacement, freshRunner];
    await forward(runner, host, Buffer.from([4]));

    const oldClosed = [event(host, "close"), event(runner, "close")];
    assert.equal((await reset(2)).status, 204);
    [[host, runner]] = await Promise.all([pair(2), ...oldClosed])
        .catch(error => { throw new Error("generation reset did not close both old legs", { cause: error }); });
    await event(connect("runner", 1), "error");
    assert.deepEqual(await presence(), { online: true, channels: 0 }, "the hosted generation's runner is online");
    // The runner's primary leg reports its load, which presence returns.
    assert.equal((await (await hostedStatus()).json()).load, null, "no load before a report");
    runner.send('edge-load-v1:{"jobs":2,"load1":0.5,"mem_used":3,"mem_total":8}');
    let load;
    for (let n = 0; n < 60 && !load; n++) {
        load = (await (await hostedStatus()).json()).load;
        if (!load) await delay(50);
    }
    assert.ok(Number.isSafeInteger(load?.sampled_at), "the report is stamped", load);
    assert.deepEqual({ ...load, sampled_at: 0 }, { jobs: 2, load1: 0.5, mem_used: 3, mem_total: 8, sampled_at: 0 });
    // A newer runner adds its machine's readings, which pass through whole.
    const readings = { sampled_at: 9, cpu_percent: 12.5, temperature_c: null, system: { cpu: "a processor".repeat(200) } };
    runner.send("edge-load-v1:" + JSON.stringify({ jobs: 0, load1: null, mem_used: null, mem_total: null, readings }));
    for (let n = 0; n < 60 && !load.readings; n++) {
        load = (await (await hostedStatus()).json()).load;
        if (!load.readings) await delay(50);
    }
    assert.deepEqual(load.readings, readings);
    // The limit is 4,096 bytes, however few characters they are.
    const sized = (jobs, bytes) => {
        const message = cpu => "edge-load-v1:" + JSON.stringify({ jobs, load1: null, mem_used: null, mem_total: null,
            readings: { system: { cpu } } });
        const wide = "漢".repeat(1000);
        return message(wide + "x".repeat(bytes - Buffer.byteLength(message(wide))));
    };
    runner.send(sized(8, 4096));
    for (let n = 0; n < 60 && load.jobs === 0; n++) {
        load = (await (await hostedStatus()).json()).load;
        if (load.jobs === 0) await delay(50);
    }
    assert.equal(load.jobs, 8, "a message of exactly the limit is taken");
    // One byte more is no load report, and nothing else that a runner sends.
    const tooLong = [event(host, "close"), event(runner, "close")];
    runner.send(sized(9, 4097));
    await Promise.all(tooLong);
    [host, runner] = await pair(2);
    // Reconciliation is initiated by fresh endpoint traffic, not by replay
    // from the relay. The fake runner still holds its application evidence.
    const retained = Buffer.from("retained-job-fixture");
    await forward(host, runner, Buffer.from("inspect-retained"));
    await forward(runner, host, retained);

    const overflow = [event(host, "close"), event(runner, "close")];
    for (let n = 0; n < 9; n++) host.send(Buffer.from([n]));
    await Promise.all(overflow)
        .catch(error => { throw new Error("overflow did not close both legs", { cause: error }); });
    [host, runner] = await pair(2);
    await forward(runner, host, Buffer.from([4, 5, 6]));

    // A hosted object's channel: the relay asks the runner's primary leg to
    // dial a channel leg and pairs only that leg with the hosted leg.
    const opened = event(runner, "message");
    const hosted = new WebSocket("ws://" + base + route + "?hosted=1");
    hosted.binaryType = "arraybuffer";
    sockets.push(hosted);
    await event(hosted, "open");
    const open = (await opened).data;
    assert.match(open, /^edge-open-v2:[0-9a-f-]{36}$/);
    await event(connect("runner", 2, assertion("runner"), route, "00000000-0000-4000-8000-00000000dead"), "error");
    const hostedReady = event(hosted, "message");
    const channelLeg = connect("runner", 2, assertion("runner"), route, open.slice("edge-open-v2:".length));
    const ready = await Promise.all([hostedReady, event(channelLeg, "message")]);
    assert.deepEqual(ready.map(message => message.data), ["edge-ready-v1", "edge-ready-v1"]);
    await forward(hosted, channelLeg, Buffer.from([9]));
    await forward(channelLeg, hosted, Buffer.from([8]));
    const channelClosed = event(channelLeg, "close");
    hosted.close();
    await channelClosed;
    // The primary pair is untouched by the channel's loss.
    await forward(host, runner, Buffer.from([7]));
    await settle({ online: true, channels: 0 }, "a closed channel stops counting");

    const hostedChannel = async () => {
        const request = event(runner, "message");
        const leg = new WebSocket("ws://" + base + route + "?hosted=1");
        leg.binaryType = "arraybuffer";
        sockets.push(leg);
        await event(leg, "open");
        const id = (await request).data.slice("edge-open-v2:".length);
        const legReady = event(leg, "message");
        const peer = connect("runner", 2, assertion("runner"), route, id);
        await Promise.all([legReady, event(peer, "message")]);
        return [leg, peer];
    };
    // The deployment's MAX_CHANNELS (2 here) caps hosted legs per machine.
    let baseline = (await inspect()).probes.length;
    for (let n = 0; n < 60 && baseline > 2; n++) {
        await delay(50);
        baseline = (await inspect()).probes.length;
    }
    assert.equal(baseline, 2, "only the primary pair is live");
    const capped = [await hostedChannel(), await hostedChannel()];
    // A host leg and its runner leg are one channel.
    assert.deepEqual(await presence(), { online: true, channels: 2 }, "live hosted channels are counted");
    // A runner that declares no cap is held to the deployment's 2 here.
    assert.equal((await (await hostedStatus()).json()).cap, 2, "the cap is the deployment's");
    const refused = new WebSocket("ws://" + base + route + "?hosted=1");
    sockets.push(refused);
    await event(refused, "error");
    for (const [leg] of capped) leg.close();
    let remaining = (await inspect()).probes.length;
    for (let n = 0; n < 60 && remaining > baseline; n++) {
        await delay(50);
        remaining = (await inspect()).probes.length;
    }
    assert.equal(remaining, baseline, "closed channels freed their slots");

    // Hosted legs expire alone: the alarm retires an expired channel pair
    // while the primary pair and a younger channel keep running.
    const [older, olderPeer] = await hostedChannel();
    await delay(1_500);
    const [younger, youngerPeer] = await hostedChannel();
    const legs = (await inspect()).probes.length;
    // The relay retires the older pair at its expiry; the clients' close
    // handshake may lag, so count the relay's live legs instead.
    let live = legs;
    for (let n = 0; n < 60 && live > legs - 2; n++) {
        await delay(50);
        live = (await inspect()).probes.length;
    }
    assert.equal(live, legs - 2, "the expired channel pair stayed open");
    void older;
    void olderPeer;
    await forward(younger, youngerPeer, Buffer.from([6]));
    await forward(host, runner, Buffer.from([5]));
    younger.close();
    const lost = event(runner, "close");
    host.close();
    await lost.catch(error => { throw new Error("peer did not close on link loss", { cause: error }); });
    await settle({ online: false, channels: 0 }, "a lost runner leg is offline");

    // A runner that declares one channel gets one: the next hosted leg is
    // refused at once with the use and the cap, not left waiting for a dial
    // the runner would never make.
    [host, runner] = await pair(2, assertion("runner"), 1);
    assert.equal((await (await hostedStatus()).json()).cap, 1, "the runner's declared cap is lower");
    const [only] = [await hostedChannel()];
    const asked = Date.now();
    const overCap = await (await fetch("http://" + base + route + "?hosted-try")).json();
    assert.deepEqual(overCap, { status: 429, body: { used: 1, cap: 1 } }, "a leg past the runner's cap is refused");
    assert.ok(Date.now() - asked < 2_000, "the refusal is immediate");
    only[0].close();
    const declaredLost = event(runner, "close");
    host.close();
    await declaredLost;
    await settle({ online: false, channels: 0 }, "the declaring runner's leg is gone");
    const expires = Math.floor(Date.now() / 1000) + 8;
    await pair(2, assertion("runner", { exp: expires }));
    // The alarm must retire both attachments even without application traffic.
    await delay(Math.max(0, expires * 1000 - Date.now()));
    let attached;
    for (let n = 0; n < 30; n++) {
        attached = (await inspect()).probes.length;
        if (!attached) break;
        await delay(100);
    }
    assert.equal(attached, 0);
    assert.deepEqual(await presence(), { online: false, channels: 0 }, "an expired runner leg is offline");
    await event(connect("runner", 2, assertion("runner", { exp: expires })), "error");
    console.log("workerd runner-link: ingress, hibernation, credit limits, reset, hosted channels, hosted presence, and fresh reconciliation traffic passed");
}

try {
    await copyFile(new URL("../src/worker.mjs", import.meta.url), join(tmp, "worker.mjs"));
    await copyFile(new URL("../../host/src/access.mjs", import.meta.url), join(tmp, "access.mjs"));
    await copyFile(new URL("fixture.mjs", import.meta.url), join(tmp, "fixture.mjs"));
    await mkdir(join(tmp, "relay-state"));
    await writeFile(join(tmp, "certs.mjs"),
        'export default { fetch() { return Response.json(' + JSON.stringify({ keys: [jwk] }) + '); } };');
    await writeFile(join(tmp, "local.capnp"), `
using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
    services = [
        (name = "relay", worker = (
            compatibilityDate = "2026-11-29", globalOutbound = "certs",
            modules = [
                (name = "runner-link/src/fixture.mjs", esModule = embed "fixture.mjs"),
                (name = "runner-link/src/worker.mjs", esModule = embed "worker.mjs"),
                (name = "host/src/access.mjs", esModule = embed "access.mjs"),
            ],
            bindings = [(name = "RUNNER_LINK", durableObjectNamespace = "RunnerLink"), (name = "ROUTE", text = "${route}")],
            durableObjectNamespaces = [(className = "RunnerLink", uniqueKey = "runner-link-test")],
            durableObjectStorage = (localDisk = "relay-state")
        )),
        (name = "relay-state", disk = (path = "relay-state", writable = true)),
        (name = "certs", worker = (compatibilityDate = "2026-11-29", modules = [(name = "certs.mjs", esModule = embed "certs.mjs")]))
    ],
    sockets = [(name = "relay", address = "127.0.0.1:0", http = (), service = "relay")]
);
`);
    child = spawn(workerd, ["serve", "--experimental", "--control-fd", "3", "local.capnp"], {
        cwd: tmp, stdio: ["ignore", "ignore", "inherit", "pipe"],
    });
    exited = new Promise((resolve, reject) => {
        child.once("exit", resolve);
        child.once("error", reject);
    });
    const port = await Promise.race([
        (async () => {
            for await (const line of createInterface({ input: child.stdio[3] })) {
                const event = JSON.parse(line);
                if (event.event === "listen") return event.port;
            }
            throw new Error("workerd closed its control pipe");
        })(),
        exited.then(code => { throw new Error("workerd exited: " + code); }),
        delay(15_000, null, { signal: tasks.signal }).then(() => { throw new Error("workerd startup timeout"); }),
    ]);
    tasks.abort();
    await run(port);
} finally {
    tasks.abort();
    for (const socket of sockets) socket.close();
    if (child && child.exitCode === null && child.signalCode === null) {
        child.kill();
        const stopped = await Promise.race([exited.then(() => true), delay(500, false)]);
        if (!stopped) {
            child.kill("SIGKILL");
            await exited;
        }
    }
    await rm(tmp, { recursive: true, force: true });
}
