#!/bin/sh
set -eu

node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
here=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
worker_version=$(cat "$here/../../../../examples/wasm-worker/tests/workerd-version")
skip() {
    printf 'SKIP runner-link: %s\n' "$1"
    exit 0
}
command -v "$node" >/dev/null || skip "Node.js 22+ is not on PATH"
"$node" -e 'if (+process.versions.node.split(".")[0] < 22 || typeof WebSocket !== "function") process.exit(1)' || skip "Node.js 22+ with WebSocket is required"
command -v "$workerd" >/dev/null || skip "workerd $worker_version is not on PATH"
[ "$("$workerd" --version)" = "workerd $worker_version" ] || skip "workerd $worker_version is required"
exec "$node" "$here/workerd.mjs" "$(command -v "$workerd")"
