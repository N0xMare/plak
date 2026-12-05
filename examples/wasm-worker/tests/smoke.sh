#!/bin/sh
set -eu

example=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
worker_version=2026-11-29
bindgen_version=0.2.129

node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
bindgen=${PLAK_WASM_BINDGEN:-wasm-bindgen}
skip_both() {
    printf 'SKIP wasm-worker Node transport harness: %s\n' "$1"
    printf 'SKIP wasm-worker workerd smoke: %s\n' "$1"
    exit 0
}
command -v "$node" >/dev/null || skip_both "Node.js 22+ is not on PATH"
"$node" -e 'if (+process.versions.node.split(".")[0] < 22) process.exit(1)' || skip_both "Node.js 22+ is required"
command -v "$bindgen" >/dev/null || skip_both "wasm-bindgen $bindgen_version is not on PATH"
[ "$("$bindgen" --version)" = "wasm-bindgen $bindgen_version" ] || skip_both "wasm-bindgen $bindgen_version is required"
cd "$example"
rustup target list --installed | grep -qx wasm32-unknown-unknown || skip_both "the pinned Rust toolchain needs wasm32-unknown-unknown"

target_dir=${CARGO_TARGET_DIR:-"$example/target"}
case "$target_dir" in /*) ;; *) target_dir="$(pwd)/$target_dir";; esac
cargo build --locked --manifest-path "$example/Cargo.toml" --target-dir "$target_dir" --target wasm32-unknown-unknown --release
bundle=$(mktemp -d)
trap 'rm -rf -- "$bundle"' EXIT
"$bindgen" --target web --out-dir "$bundle" "$target_dir/wasm32-unknown-unknown/release/plakous_wasm_worker.wasm"
printf '%s\n' '{"type":"module"}' > "$bundle/package.json"
if "$node" -e 'const [major, minor] = process.versions.node.split(".").map(Number); if (major === 22 && minor < 16) process.exit(1); require("node:sqlite")' >/dev/null 2>&1; then
    "$node" "$example/tests/sql-port.mjs" "$bundle"
else
    printf '%s\n' 'SKIP wasm-worker Node transport harness: Node.js 22.16+ with node:sqlite is required'
fi
if command -v "$workerd" >/dev/null && [ "$("$workerd" --version)" = "workerd $worker_version" ]; then
    "$node" "$example/tests/smoke.mjs" "$(command -v "$workerd")" "$bundle"
else
    printf 'SKIP wasm-worker workerd smoke: workerd %s is required\n' "$worker_version"
fi
