using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [
        (name = "disk", disk = (path = "durable", writable = true)),
        (name = "host", worker = (
            compatibilityDate = "2026-11-29",
            # The public web `fetch_url` reaches is the fixture's `docs.example`.
            globalOutbound = "gateway",
            durableObjectStorage = (localDisk = "disk"),
            durableObjectNamespaces = [
                (className = "TestLine", uniqueKey = "test-line-object", enableSql = true),
                (className = "TreeDriver", uniqueKey = "test-tree-driver", enableSql = true),
                (className = "SettingsHome", uniqueKey = "test-settings-home", enableSql = true),
            ],
            bindings = [
                (name = "LINE", durableObjectNamespace = "TestLine"),
                (name = "TREE", durableObjectNamespace = "TreeDriver"),
                (name = "HOME", durableObjectNamespace = "SettingsHome"),
                (name = "GATEWAY", service = "gateway"),
                (name = "GATEWAY_KEY", text = "offline-line-gateway"),
                # Idle lines release at once; a stage sets a warm window per object.
                (name = "LINE_WARM_MS", text = "0"),
                # MCP for the `codemode`, `cells` and `cells_py` templates; the retired `code_mode`
                # switch, which still parses and offers nothing, for `codemode`; the external agent
                # tools for the `amp` and `cells_amp` templates.
                (name = "LINE_TOOLS", text = "{\"templates\":{\"amp\":{\"external_agents\":true,\"exposure\":{\"amp\":\"eager\"}},\"codemode\":{\"code_mode\":true,\"mcp\":[\"lebop\"]},\"cells\":{\"mcp\":[\"lebop\"]},\"cells_py\":{\"mcp\":[\"lebop\"]},\"cells_amp\":{\"external_agents\":true,\"exposure\":{\"amp\":\"eager\"}},\"codex_amp\":{\"external_agents\":true,\"exposure\":{\"amp\":\"eager\"}},\"cells_web\":{\"exposure\":{\"web\":\"eager\"}},\"cells_image\":{\"exposure\":{\"image\":\"eager\"}},\"tools_anthropic\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_claude\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_openai\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_codex\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_xai\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_grok\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_openrouter\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"tools_compat\":{\"exposure\":{\"web\":\"eager\",\"image\":\"eager\"}},\"mcp_down\":{\"mcp\":[\"lebop\",\"down\"]}},\"mcp\":{\"lebop\":{\"url\":\"https://lebop.example/mcp\",\"binding\":\"LEBOP\",\"bearer_secret\":\"LEBOP_TOKEN\",\"headers\":{\"X-Lebop-Workspace\":\"ws-1\"},\"exposure\":\"eager\"},\"down\":{\"url\":\"https://lebop.example/gone\",\"binding\":\"LEBOP\"}}}"),
                # A JavaScript cell heap below the default; Python keeps its own.
                (name = "CODE_MODE_HEAP_MIB", text = "{\"javascript\":8}"),
                (name = "LEBOP", service = "lebop"),
                (name = "LEBOP_TOKEN", text = "offline-lebop-token"),
            ],
            modules = [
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
        (name = "gateway", worker = (
            compatibilityDate = "2026-11-29",
            modules = [(name = "line-gateway.mjs", esModule = embed "line-gateway.mjs")],
        )),
        (name = "lebop", worker = (
            compatibilityDate = "2026-11-29",
            modules = [(name = "lebop-mcp.mjs", esModule = embed "lebop-mcp.mjs")],
        )),
    ],
);
