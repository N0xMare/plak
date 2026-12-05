#!/bin/sh
set -eu

example=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
worker_version=$(cat "$example/tests/workerd-version")
bindgen_version=$(awk '$1 == "wasm-bindgen-cli" { print $2 }' "$example/../../tools/gate/dev-tools.pins")
[ -n "$bindgen_version" ] || { printf '%s\n' 'Missing wasm-bindgen-cli pin' >&2; exit 2; }

node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
bindgen=${PLAK_WASM_BINDGEN:-wasm-bindgen}
mode=${1:-}
case "$mode" in
    ''|--node-only) ;;
    *) printf 'usage: %s [--node-only]\n' "$0" >&2; exit 2 ;;
esac

skip_node() {
    printf 'SKIP wasm-worker Node transport harness: %s\n' "$1"
    if [ -n "${PLAK_WASM_SKIP_RECORD:-}" ]; then
        printf 'wasm-worker Node transport harness: %s\n' "$1" >> "$PLAK_WASM_SKIP_RECORD"
    fi
}

skip_both() {
    skip_node "$1"
    if [ "$mode" != --node-only ]; then
        printf 'SKIP wasm-worker workerd smoke: %s\n' "$1"
    fi
    exit 0
}
command -v "$node" >/dev/null || skip_both "Node.js is not on PATH"
node_sql=false
if "$node" -e 'if (typeof require("node:sqlite").StatementSync.prototype.setReturnArrays !== "function") process.exit(1)' >/dev/null 2>&1; then
    node_sql=true
elif [ "$mode" = --node-only ]; then
    skip_both "node:sqlite with StatementSync.setReturnArrays is required"
fi
command -v "$bindgen" >/dev/null || skip_both "wasm-bindgen $bindgen_version is not on PATH"
[ "$("$bindgen" --version)" = "wasm-bindgen $bindgen_version" ] || skip_both "wasm-bindgen $bindgen_version is required"
cd "$example"
rustup target list --installed | grep -qx wasm32-unknown-unknown || skip_both "the pinned Rust toolchain needs wasm32-unknown-unknown"

target_dir=${CARGO_TARGET_DIR:-"$example/target"}
case "$target_dir" in /*) ;; *) target_dir="$(pwd)/$target_dir";; esac
cargo build --locked --manifest-path "$example/Cargo.toml" --target-dir "$target_dir" --target wasm32-unknown-unknown --release --features gateway-binding-proof
bundle=$(mktemp -d)
trap 'rm -rf -- "$bundle"' EXIT
"$bindgen" --target web --out-dir "$bundle" "$target_dir/wasm32-unknown-unknown/release/plakous_wasm_worker.wasm"
cp "$example/../../deploy/cloudflare/host/gateway.mjs" "$bundle/gateway.mjs"
printf '%s\n' '{"type":"module"}' > "$bundle/package.json"
# The gateway-binding build imports the deployment adapter beside its glue.
cp "$example/../../deploy/cloudflare/host/gateway.mjs" "$bundle/gateway.mjs"
if [ "$node_sql" = true ]; then
    "$node" "$example/tests/sql-port.mjs" "$bundle"
else
    skip_node 'node:sqlite with StatementSync.setReturnArrays is required'
fi
if [ "$mode" = --node-only ]; then exit 0; fi
if command -v "$workerd" >/dev/null && [ "$("$workerd" --version)" = "workerd $worker_version" ]; then
    "$node" "$example/tests/smoke.mjs" "$(command -v "$workerd")" "$bundle"
else
    printf 'SKIP wasm-worker workerd smoke: workerd %s is required\n' "$worker_version"
fi
