using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Line", uniqueKey = "test-line-object", enableSql = true),
                (className = "TreeDriver", uniqueKey = "test-tree-driver", enableSql = true),
            ],
            bindings = [
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "TREE", durableObjectNamespace = "TreeDriver"),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", text = "offline-line-gateway"),
                (name = "LINE_TEST_HOOKS", text = "enabled"),
            ],
            modules = [
                (name = "line-harness.mjs", esModule = embed "line-harness.mjs"),
                (name = "worker.mjs", esModule = embed "worker.mjs"),
                (name = "adapters.mjs", esModule = embed "adapters.mjs"),
                (name = "gateway.mjs", esModule = embed "gateway.mjs"),
                (name = "binary-id.mjs", esModule = embed "binary-id.mjs"),
                (name = "src/ingress.mjs", esModule = embed "src/ingress.mjs"),
                (name = "src/home.mjs", esModule = embed "src/home.mjs"),
                (name = "src/wire.mjs", esModule = embed "src/wire.mjs"),
                (name = "plakd_cloudflare.js", esModule = embed "plakd_cloudflare.js"),
                (name = "plakd_cloudflare_bg.wasm", wasm = embed "plakd_cloudflare_bg.wasm"),
            ],
        )),
        (name = "gateway", worker = (
            compatibilityDate = "2026-11-29",
            modules = [(name = "line-gateway.mjs", esModule = embed "line-gateway.mjs")],
        )),
    ],
);
