#!/bin/sh
set -eu

tests=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}
worker_version=$(awk '$1 == "workerd" { print $2; exit }' "$tests/../../../../tools/gate/dev-tools.pins")
[ -n "$worker_version" ] || { printf '%s\n' 'Missing workerd pin' >&2; exit 2; }

skip() {
    printf 'SKIP cloudflare-host ingress: %s\n' "$1"
    if [ -n "${PLAK_WASM_SKIP_RECORD:-}" ]; then
        printf 'cloudflare-host ingress: %s\n' "$1" >> "$PLAK_WASM_SKIP_RECORD"
    fi
}

cd "$tests"
if command -v "$node" >/dev/null &&
    "$node" -e 'if (!globalThis.crypto?.subtle || !Response.json || !globalThis.AbortController) process.exit(1)' >/dev/null 2>&1; then
    "$node" --input-type=module -e 'await (await import("./ingress.mjs")).testIngress()'
    printf '%s\n' 'PASS cloudflare-host ingress (Node)'
    "$node" backoff.mjs
    "$node" adapters.mjs
    "$node" home-stops.mjs
else
    skip "Node with global Web Crypto, Response.json and AbortController is required"
fi

if command -v "$workerd" >/dev/null && [ "$("$workerd" --version)" = "workerd $worker_version" ]; then
    "$workerd" test ingress.capnp config:ingress:ingress
else
    skip "workerd $worker_version is required"
fi
