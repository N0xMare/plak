using Workerd = import "/workerd/workerd.capnp";

const config :Workerd.Config = (
    services = [
        (name = "keys", worker = (
            compatibilityDate = "2026-11-29",
            modules = [
                (name = "runner-keys.mjs", esModule = embed "runner-keys.mjs"),
                (name = "adapters.mjs", esModule = embed "adapters.mjs"),
                (name = "gateway.mjs", esModule = embed "gateway.mjs"),
                (name = "plakd_cloudflare.js", esModule = embed "plakd_cloudflare.js"),
                (name = "plakd_cloudflare_bg.wasm", wasm = embed "plakd_cloudflare_bg.wasm"),
            ],
        )),
    ],
);
