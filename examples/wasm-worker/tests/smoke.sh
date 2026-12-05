#!/bin/sh
set -eu

example=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
worker_version=2026-11-29
bindgen_version=0.2.129

node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
bindgen=${PLAK_WASM_BINDGEN:-wasm-bindgen}
skip() {
    printf 'SKIP wasm-worker: %s; see examples/wasm-worker/README.md\n' "$1"
    exit 0
}
command -v "$node" >/dev/null || skip "Node.js 22.16+ is not on PATH"
command -v "$workerd" >/dev/null || skip "workerd $worker_version is not on PATH"
command -v "$bindgen" >/dev/null || skip "wasm-bindgen $bindgen_version is not on PATH"
[ "$("$workerd" --version)" = "workerd $worker_version" ] || skip "workerd $worker_version is required"
[ "$("$bindgen" --version)" = "wasm-bindgen $bindgen_version" ] || skip "wasm-bindgen $bindgen_version is required"
"$node" -e 'const [major, minor] = process.versions.node.split(".").map(Number); if (major < 22 || (major === 22 && minor < 16)) process.exit(1)' || skip "Node.js 22.16+ is required"
cd "$example"
rustup target list --installed | grep -qx wasm32-unknown-unknown || skip "the pinned Rust toolchain needs wasm32-unknown-unknown"

target_dir=${CARGO_TARGET_DIR:-"$example/target"}
case "$target_dir" in /*) ;; *) target_dir="$(pwd)/$target_dir";; esac
cargo build --locked --manifest-path "$example/Cargo.toml" --target-dir "$target_dir" --target wasm32-unknown-unknown --release
bundle=$(mktemp -d)
trap 'rm -rf -- "$bundle"' EXIT
"$bindgen" --target web --out-dir "$bundle" "$target_dir/wasm32-unknown-unknown/release/plakous_wasm_worker.wasm"
"$node" "$example/tests/smoke.mjs" "$(command -v "$workerd")" "$bundle"
