#!/bin/sh
set -eu

host=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
python3 "$host/check-config.py" "${PLAK_CLOUDFLARE_CONFIG:-"$host/wrangler.template.toml"}"
bundle=${1:-"$host/target/worker"}
mkdir -p "$bundle"
bundle=$(CDPATH="" cd -- "$bundle" && pwd)
cd "$root"

bindgen_version=$(awk '$1 == "wasm-bindgen-cli" { print $2 }' tools/gate/dev-tools.pins)
[ -n "$bindgen_version" ] && [ "$(wasm-bindgen --version)" = "wasm-bindgen $bindgen_version" ] || {
    printf 'wasm-bindgen %s is required\n' "$bindgen_version" >&2
    exit 2
}

triple=wasm32-unknown-unknown
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
cargo rustc --locked -p plakd-cloudflare --lib --target "$triple" --target-dir "$target_dir" --release -- -D warnings
wasm-bindgen --target web --omit-default-module-path --out-dir "$bundle" \
    "$target_dir/$triple/release/plakd_cloudflare.wasm"
wasm-opt -Os --all-features "$bundle/plakd_cloudflare_bg.wasm" \
    -o "$bundle/plakd_cloudflare_bg.wasm"
cp "$host/worker.mjs" "$host/adapters.mjs" "$bundle/"
mkdir -p "$bundle/src"
cp "$host/src/ingress.mjs" "$host/src/home.mjs" "$bundle/src/"
