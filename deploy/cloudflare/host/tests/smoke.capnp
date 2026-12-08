using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Home", uniqueKey = "test-home", enableSql = true),
                (className = "Tree", uniqueKey = "test-tree", enableSql = true),
                (className = "Line", uniqueKey = "test-line", enableSql = true),
            ],
            bindings = [
                (name = "HOME", durableObjectNamespace = "Home"),
                (name = "TREE", durableObjectNamespace = "Tree"),
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "ACCESS_ADMIN_CLIENT_ID", text = "test-owner"),
                (name = "NATIVE_WIRE", text = embed "wire-native-v14.json"),
                (name = "GATEWAY_KEY", text = "offline-smoke-placeholder"),
            ],
            modules = [
                (name = "smoke.mjs", esModule = embed "smoke.mjs"),
                (name = "worker.mjs", esModule = embed "worker.mjs"),
                (name = "adapters.mjs", esModule = embed "adapters.mjs"),
                (name = "binary-id.mjs", esModule = embed "binary-id.mjs"),
                (name = "gateway.mjs", esModule = embed "gateway.mjs"),
                (name = "src/ingress.mjs", esModule = embed "src/ingress.mjs"),
                (name = "src/access.mjs", esModule = embed "src/access.mjs"),
                (name = "src/home.mjs", esModule = embed "src/home.mjs"),
                (name = "src/wire.mjs", esModule = embed "src/wire.mjs"),
                (name = "plakd_cloudflare.js", esModule = embed "plakd_cloudflare.js"),
                (name = "plakd_cloudflare_bg.wasm", wasm = embed "plakd_cloudflare_bg.wasm"),
            ],
        )),
    ],
);
