using Workerd = import "/workerd/workerd.capnp";

# The `plak` command line against the self-hosted host: the local entry's
# ingress and the real Home, Tree and Line objects, a paired fake runner
# through the real relay object, and the scripted fixture gateway. Endpoint
# keys are generated per run; tests/runner-config.mjs fills them in. `cli.sh`
# serves it and points the sockets at loopback ports.
const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "web", disk = (path = "web", writable = false)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Home", uniqueKey = "cli-home", enableSql = true),
                (className = "Tree", uniqueKey = "cli-tree", enableSql = true),
                (className = "Line", uniqueKey = "cli-line", enableSql = true),
                (className = "FakeRunner", uniqueKey = "cli-fake-runner", enableSql = true),
            ],
            bindings = [
                (name = "HOME", durableObjectNamespace = "Home"),
                (name = "TREE", durableObjectNamespace = "Tree"),
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "FAKE_RUNNER", durableObjectNamespace = "FakeRunner"),
                (name = "RUNNER_LINK", durableObjectNamespace = (className = "RunnerLink", serviceName = "relay")),
                (name = "ASSETS", service = "assets"),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", text = "offline-line-gateway"),
                (name = "PLAK_LOCAL_MODE", text = "loopback"),
                (name = "WEB_ORIGIN", fromEnvironment = "PLAK_LOCAL_ORIGIN"),
                (name = "LOCAL_PRINCIPAL", fromEnvironment = "PLAK_LOCAL_PRINCIPAL"),
                (name = "ACCESS_ADMIN_CLIENT_ID", text = "local-owner"),
                (name = "LOCAL_ADMIN_TOKEN", fromEnvironment = "PLAK_LOCAL_ADMIN_TOKEN"),
                (name = "LOCAL_BROWSER_TOKEN", fromEnvironment = "PLAK_LOCAL_BROWSER_TOKEN"),
                (name = "HOME_ID", text = "00000000-0000-4000-8000-0000000000aa"),
                (name = "RELAY_URL", text = "wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa"),
                (name = "RUNNER_EDGE_KEY", text = "@HOST_KEY@"),
                (name = "HOST_PUBLIC_KEY", text = "@HOST_PUBLIC@"),
                (name = "FAKE_RUNNER_KEY", text = "@RUNNER_KEY@"),
                (name = "FAKE_RUNNER_KEY_2", text = "@RUNNER_KEY_2@"),
                (name = "FAKE_RUNNER_PUBLIC", text = "@RUNNER_PUBLIC@"),
                (name = "FAKE_RUNNER_PUBLIC_2", text = "@RUNNER_PUBLIC_2@"),
                (name = "RUNNERS", text = "{\"fake\":{\"relay\":\"wss://relay.test/v1/test/c2860307d791f8c906d07dff32e4db814e37106010fd655ae217a4dbba8c3063/00000000-0000-4000-8000-0000000000aa\",\"runner_key\":\"@RUNNER_PUBLIC@\",\"runner_id\":\"fake-runner\",\"machine_id\":\"fixture-machine\"}}"),
            ],
            modules = [
                (name = "cli-entry.mjs", esModule = embed "cli-entry.mjs"),
                (name = "worker-local.mjs", esModule = embed "worker-local.mjs"),
                (name = "local-auth.mjs", esModule = embed "local-auth.mjs"),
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
            durableObjectNamespaces = [(className = "RunnerLink", uniqueKey = "cli-runner-link", enableSql = true)],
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
        (name = "assets", worker = (
            compatibilityDate = "2026-11-29",
            bindings = [(name = "WEB", service = "web")],
            modules = [(name = "assets.mjs", esModule = embed "assets.mjs")],
        )),
        # Test control on its own loopback socket: starts the fake runner,
        # reports what it ran and sets the fixture gateway's switches. Never
        # reachable through the host's ingress.
        (name = "control", worker = (
            compatibilityDate = "2026-11-29",
            bindings = [
                (name = "FAKE_RUNNER", durableObjectNamespace = (className = "FakeRunner", serviceName = "host")),
                (name = "GATEWAY", service = "gateway"),
            ],
            modules = [(name = "cli-control.mjs", esModule = embed "cli-control.mjs")],
        )),
    ],
    sockets = [
        (name = "http", address = "127.0.0.1:8788", http = (), service = "host"),
        (name = "control", address = "127.0.0.1:8789", http = (), service = "control"),
    ],
);
