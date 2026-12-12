using Workerd = import "/workerd/workerd.capnp";

# A session deleted as soon as its turn with runner work ends, and tool turns
# under Cloudflare's call depth limit, through the real Home, Tree and Line
# and a fake runner behind the real relay. Endpoint keys
# are generated per run; tests/runner-config.mjs fills them in.
const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Line", uniqueKey = "test-delete-line", enableSql = true),
                (className = "Home", uniqueKey = "test-delete-home", enableSql = true),
                (className = "Tree", uniqueKey = "test-delete-tree", enableSql = true),
                (className = "FakeRunner", uniqueKey = "test-delete-runner", enableSql = true),
            ],
            bindings = [
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "HOME", durableObjectNamespace = "Home"),
                (name = "TREE", durableObjectNamespace = "Tree"),
                (name = "FAKE_RUNNER", durableObjectNamespace = "FakeRunner"),
                (name = "RUNNER_LINK", durableObjectNamespace = (className = "RunnerLink", serviceName = "relay")),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", text = "offline-line-gateway"),
                (name = "HOME_ID", text = "00000000-0000-4000-8000-0000000000aa"),
                (name = "RELAY_URL", text = "wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa"),
                (name = "RUNNER_EDGE_KEY", text = "@HOST_KEY@"),
                (name = "HOST_PUBLIC_KEY", text = "@HOST_PUBLIC@"),
                (name = "FAKE_RUNNER_KEY", text = "@RUNNER_KEY@"),
                (name = "FAKE_RUNNER_PUBLIC", text = "@RUNNER_PUBLIC@"),
                (name = "ACCESS_ADMIN_CLIENT_ID", text = "pair-owner"),
                (name = "RUNNERS", text = "{\"fake\":{\"relay\":\"wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa\",\"runner_key\":\"@RUNNER_PUBLIC@\",\"runner_id\":\"fake-runner\",\"machine_id\":\"fixture-machine\"}}"),
            ],
            modules = [
                (name = "delete-harness.mjs", esModule = embed "delete-harness.mjs"),
                (name = "e2e.mjs", esModule = embed "e2e.mjs"),
                (name = "runner-harness.mjs", esModule = embed "runner-harness.mjs"),
                (name = "line-harness.mjs", esModule = embed "line-harness.mjs"),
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
        (name = "relay", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [(className = "RunnerLink", uniqueKey = "test-delete-link", enableSql = true)],
            bindings = [
                (name = "RUNNER_LINK", durableObjectNamespace = "RunnerLink"),
                (name = "ACCESS_ISSUER", text = "https://fixture.cloudflareaccess.com"),
                (name = "LINK_POLICY", text = "{\"/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa\":{\"audience\":\"a\",\"host\":\"h\",\"runner\":\"r\",\"generation\":1,\"hosted\":true}}"),
            ],
            modules = [
                (name = "runner-link/src/worker.mjs", esModule = embed "relay-worker.mjs"),
                (name = "host/src/access.mjs", esModule = embed "src/access.mjs"),
            ],
        )),
        (name = "gateway", worker = (
            compatibilityDate = "2026-11-29",
            modules = [(name = "line-gateway.mjs", esModule = embed "line-gateway.mjs")],
        )),
    ],
);
