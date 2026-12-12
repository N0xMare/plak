using Workerd = import "/workerd/workerd.capnp";

# The self-hosted local host: the deployed Worker bundle and its SQLite Durable
# Objects under pinned workerd, without a Cloudflare account. Its entry is
# worker-local.mjs, which serves ingress through local-auth.mjs instead of
# Cloudflare Access. `run.sh` copies this file next to a built bundle and
# points the `disk` and `web` services at the state and asset directories, the
# `http` socket at a loopback port, and the `gateway` service at a loopback
# plak-gateway. Secrets come from the environment, never from this file.
const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "web", disk = (path = "web", writable = false)),
        # The host's own Fetch reaches public addresses only, as Cloudflare's
        # does: `fetch_url` and MCP servers without a binding resolve no
        # loopback, LAN or metadata address (spec 04 §2.8). The gateway is
        # reached through its binding below, never through this service.
        (name = "internet", network = (allow = ["public"], tlsOptions = (trustBrowserCas = true))),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            globalOutbound = "internet",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "Home", uniqueKey = "plak-local-home", enableSql = true),
                (className = "Tree", uniqueKey = "plak-local-tree", enableSql = true),
                (className = "Line", uniqueKey = "plak-local-line", enableSql = true),
            ],
            bindings = [
                (name = "HOME", durableObjectNamespace = "Home"),
                (name = "TREE", durableObjectNamespace = "Tree"),
                (name = "LINE", durableObjectNamespace = "Line"),
                (name = "RUNNER_LINK", durableObjectNamespace = (className = "RunnerLink", serviceName = "relay")),
                (name = "ASSETS", service = "assets"),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", fromEnvironment = "PLAK_LOCAL_GATEWAY_KEY"),
                (name = "PLAK_LOCAL_MODE", text = "loopback"),
                (name = "WEB_ORIGIN", fromEnvironment = "PLAK_LOCAL_ORIGIN"),
                (name = "LOCAL_PRINCIPAL", fromEnvironment = "PLAK_LOCAL_PRINCIPAL"),
                (name = "ACCESS_ADMIN_CLIENT_ID", text = "local-owner"),
                (name = "LOCAL_ADMIN_TOKEN", fromEnvironment = "PLAK_LOCAL_ADMIN_TOKEN"),
                (name = "LOCAL_BROWSER_TOKEN", fromEnvironment = "PLAK_LOCAL_BROWSER_TOKEN"),
                # Optional heap bounds of Code Mode cells, as JSON in MiB.
                (name = "CODE_MODE_HEAP_MIB", fromEnvironment = "PLAK_LOCAL_CODE_MODE_HEAP_MIB"),
            ],
            modules = [
                (name = "worker-local.mjs", esModule = embed "worker-local.mjs"),
                (name = "local-auth.mjs", esModule = embed "local-auth.mjs"),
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
        # The runner relay object, persisted with the rest. Its public edge
        # admits runners only through Cloudflare Access, so with an empty
        # policy no route is reachable and every runner leg stays offline.
        (name = "relay", worker = (
            compatibilityDate = "2026-11-29",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [(className = "RunnerLink", uniqueKey = "plak-local-runner-link", enableSql = true)],
            bindings = [
                (name = "RUNNER_LINK", durableObjectNamespace = "RunnerLink"),
                (name = "LINK_POLICY", text = "{}"),
            ],
            modules = [
                (name = "runner-link/src/worker.mjs", esModule = embed "relay-worker.mjs"),
                (name = "host/src/access.mjs", esModule = embed "src/access.mjs"),
            ],
        )),
        (name = "assets", worker = (
            compatibilityDate = "2026-11-29",
            bindings = [(name = "WEB", service = "web")],
            modules = [(name = "assets.mjs", esModule = embed "assets.mjs")],
        )),
        (name = "gateway", external = (address = "127.0.0.1:7878", http = ())),
    ],
    sockets = [(name = "http", address = "127.0.0.1:8788", http = (), service = "host")],
);
