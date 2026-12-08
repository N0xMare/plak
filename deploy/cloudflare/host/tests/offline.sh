#!/bin/sh
set -eu

node=${PLAK_WASM_NODE:-node}
if ! command -v "$node" >/dev/null || ! "$node" -e '
    const source = JSON.parse("1", (_, value, context) => context?.source);
    if (typeof JSON.rawJSON !== "function" || source !== "1") process.exit(1);
'; then
    echo 'SKIP gateway-vpc-offline: Node.js needs JSON.rawJSON and JSON.parse reviver context.source'
    exit 0
fi

if [ -z "${PLAK_TEST_BINARY:-}" ]; then
    cargo build --locked --offline -p plak-gateway --bin plak-gateway --features test-support
    PLAK_TEST_BINARY="${CARGO_TARGET_DIR:-target}/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug/plak-gateway"
    export PLAK_TEST_BINARY
fi
exec "$node" --test "$(dirname -- "$0")/gateway.test.mjs"
