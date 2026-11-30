import init, { run_proof } from "./plakous_wasm_worker.js";
import wasm from "./plakous_wasm_worker_bg.wasm";

export default {
    async fetch(request, env) {
        if (env.OFFLINE_PROOF !== "enabled" || new URL(request.url).pathname !== "/proof") {
            return new Response(null, { status: 404 });
        }
        try {
            await init({module_or_path: wasm});
            return new Response(await run_proof(), { headers: { "content-type": "application/json" } });
        } catch (error) {
            return new Response(String(error), { status: typeof error === "string" ? 500 : 503 });
        }
    },
};
