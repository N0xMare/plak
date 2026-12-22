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

# Run both adapters against the same real bindings, outside the source tree.
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
if [ -n "${1:-}" ]; then
    cp "$1"/*.js "$1"/*.wasm "$1"/*.mjs "$stage/"
    cp -R "$1/src" "$stage/"
else
    unset PLAK_HOSTED_FLAVOR
    PLAK_CLOUDFLARE_FEATURES=runner-fixture sh "$tests/../build.sh" "$stage"
fi
# Older Node releases do not infer ESM for wasm-bindgen's .js glue.
printf '%s\n' '{"type":"module"}' > "$stage/package.json"
mkdir "$stage/tests" "$stage/local"
cp "$tests"/home-stops.mjs "$tests"/ingress*.mjs "$tests/ingress.capnp" "$stage/tests/"
cp "$tests/../local/local-auth.mjs" "$stage/local/"
cd "$stage/tests"
if command -v "$node" >/dev/null &&
    "$node" --input-type=module -e '
        import * as node from "node:module";
        if (!(node.registerHooks || node.register) || !globalThis.crypto?.subtle || !globalThis.Response?.json
            || !globalThis.AbortController || !URL.canParse) process.exit(1);
    ' >/dev/null 2>&1; then
    "$node" ingress-node.mjs
    printf '%s\n' 'PASS cloudflare-host ingress (Node)'
    "$node" home-stops.mjs
    cd "$tests"
    "$node" backoff.mjs
    "$node" adapters.mjs
else
    skip "Node with module hooks, Web Crypto, Response.json, AbortController and URL.canParse is required"
fi

if command -v "$workerd" >/dev/null && [ "$("$workerd" --version)" = "workerd $worker_version" ]; then
    cd "$stage/tests"
    "$workerd" test ingress.capnp config:ingress:ingress
else
    skip "workerd $worker_version is required"
fi
