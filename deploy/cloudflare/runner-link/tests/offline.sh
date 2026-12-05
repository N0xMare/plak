#!/bin/sh
set -eu

node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
skip() {
    printf 'SKIP runner-link: %s\n' "$1"
    exit 0
}
command -v "$node" >/dev/null || skip "Node.js 22+ is not on PATH"
"$node" -e 'if (+process.versions.node.split(".")[0] < 22 || typeof WebSocket !== "function") process.exit(1)' || skip "Node.js 22+ with WebSocket is required"
command -v "$workerd" >/dev/null || skip "workerd 2026-11-29 is not on PATH"
[ "$("$workerd" --version)" = "workerd 2026-11-29" ] || skip "workerd 2026-11-29 is required"
exec "$node" "$(dirname -- "$0")/workerd.mjs" "$(command -v "$workerd")"
