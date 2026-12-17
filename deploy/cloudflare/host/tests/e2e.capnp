using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Home", uniqueKey = "e2e-home", enableSql = true),
                (className = "Tree", uniqueKey = "e2e-tree", enableSql = true),
                (className = "Line", uniqueKey = "e2e-line", enableSql = true),
            ],
            bindings = [
                (name = "HOME", durableObjectNamespace = "Home"),
                (name = "TREE", durableObjectNamespace = "Tree"),
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", text = "offline-e2e-gateway"),
                (name = "ACCESS_ADMIN_CLIENT_ID", text = "e2e-owner"),
                (name = "HOME_TEST_HOOKS", text = "enabled"),
                (name = "RUNNERS", text = "{\"remote\":{\"relay\":\"wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa\",\"runner_key\":\"runner-public\",\"runner_id\":\"remote-runner\",\"machine_id\":\"e2e-machine\"}}"),
            ],
            modules = [
                (name = "e2e.mjs", esModule = embed "e2e.mjs"),
                (name = "worker.mjs", esModule = embed "worker.mjs"),
                (name = "adapters.mjs", esModule = embed "adapters.mjs"),
                (name = "gateway.mjs", esModule = embed "gateway.mjs"),
                (name = "binary-id.mjs", esModule = embed "binary-id.mjs"),
                (name = "src/ingress.mjs", esModule = embed "src/ingress.mjs"),
                (name = "src/access.mjs", esModule = embed "src/access.mjs"),
                (name = "src/home.mjs", esModule = embed "src/home.mjs"),
                (name = "src/wire.mjs", esModule = embed "src/wire.mjs"),
                (name = "plakd_cloudflare.js", esModule = embed "plakd_cloudflare.js"),
                (name = "plakd_cloudflare_bg.wasm", wasm = embed "plakd_cloudflare_bg.wasm"),
            ],
        )),
        (name = "gateway", worker = (
            compatibilityDate = "2026-11-29",
            modules = [(name = "e2e-gateway.mjs", esModule = embed "e2e-gateway.mjs")],
        )),
    ],
);
