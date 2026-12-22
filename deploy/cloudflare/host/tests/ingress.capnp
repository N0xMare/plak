using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [(name = "ingress", worker = (
        compatibilityDate = "2026-11-29",
        durableObjectStorage = (inMemory = void),
        durableObjectNamespaces = [(className = "TestHome", uniqueKey = "ingress-test-home")],
        bindings = [(name = "HOME", durableObjectNamespace = "TestHome")],
        modules = [
            (name = "tests/ingress-workerd.mjs", esModule = embed "ingress-workerd.mjs"),
            (name = "tests/ingress.mjs", esModule = embed "ingress.mjs"),
            (name = "src/ingress.mjs", esModule = embed "../src/ingress.mjs"),
            (name = "src/access.mjs", esModule = embed "../src/access.mjs"),
            (name = "local/local-auth.mjs", esModule = embed "../local/local-auth.mjs"),
            (name = "gateway.mjs", esModule = embed "../gateway.mjs"),
            (name = "plakd_cloudflare.js", esModule = embed "../plakd_cloudflare.js"),
            (name = "plakd_cloudflare_bg.wasm", wasm = embed "../plakd_cloudflare_bg.wasm"),
            (name = "adapters.mjs", esModule = embed "../adapters.mjs"),
        ],
    ))],
);
