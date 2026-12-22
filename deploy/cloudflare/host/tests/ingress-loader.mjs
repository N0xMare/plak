// Match workerd's default WebAssembly.Module export without instantiating
// the module: wasm-bindgen's initSync supplies the imports.
export function load(url, context, next) {
    if (!url.endsWith("/plakd_cloudflare_bg.wasm")) return next(url, context);
    return {
        format: "module", shortCircuit: true,
        source: `import { readFileSync } from "node:fs";
            export default new WebAssembly.Module(readFileSync(new URL(import.meta.url)));`,
    };
}
