// Generates this run's endpoint keys with the Rust fixture build, under
// workerd, and prints them for runner-config.mjs.
import { fixture_generate_key, fixture_public_key, initSync } from "./plakd_cloudflare.js";
import wasm from "./plakd_cloudflare_bg.wasm";

export const keys = {
    test() {
        initSync({ module: wasm });
        const host = fixture_generate_key();
        const runner = fixture_generate_key();
        const rotated = fixture_generate_key();
        console.log("RUNNER-KEYS " + JSON.stringify({
            HOST_KEY: host,
            HOST_PUBLIC: fixture_public_key(host),
            RUNNER_KEY: runner,
            RUNNER_PUBLIC: fixture_public_key(runner),
            RUNNER_KEY_2: rotated,
            RUNNER_PUBLIC_2: fixture_public_key(rotated),
        }));
    },
};
