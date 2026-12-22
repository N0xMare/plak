import assert from "node:assert/strict";
import * as node from "node:module";

if (node.registerHooks) node.registerHooks(await import("./ingress-loader.mjs"));
else node.register("./ingress-loader.mjs", import.meta.url);

const { serveIngress } = await import("../src/ingress.mjs");
const { testIngress } = await import("./ingress.mjs");
const request = new Request("https://host.example.test/");
const categories = new Set();
const warn = console.warn;
console.warn = (...args) => {
    assert.equal(args.length, 1);
    categories.add(args[0]);
};
try {
    // Simulate an isolate that cannot instantiate the module, then retry.
    const { Instance } = WebAssembly;
    let failed;
    try {
        WebAssembly.Instance = class { constructor() { throw new Error("fixture"); } };
        failed = await serveIngress(request, {});
    } finally {
        WebAssembly.Instance = Instance;
    }
    assert.equal(failed.status, 503);
    assert.deepEqual([...categories], ["config"]);
    const retry = await serveIngress(request, {});
    assert.equal(retry.status, 503);
    assert.deepEqual([...failed.headers], [...retry.headers]);
    assert.equal(retry.headers.get("x-content-type-options"), "nosniff");
    await testIngress();
    assert.deepEqual(categories, new Set([
        "config", "origin", "assertion", "keys", "home", "method", "precondition", "route",
    ]));
} finally {
    console.warn = warn;
}
