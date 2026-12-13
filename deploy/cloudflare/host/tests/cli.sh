#!/bin/sh
# The `plak` command line end to end: serves the self-hosted host's entry over
# a runner-fixture bundle under workerd, with the real Home, Tree, Line and
# relay objects, a paired fake runner and the scripted fixture gateway, then
# drives the built `plak` binary through tests/cli.mjs, then `plak mcp`
# through tests/mcp.mjs.
#
# usage: cli.sh FIXTURE_BUNDLE   (a bundle built with PLAK_CLOUDFLARE_FEATURES=runner-fixture)
# PLAK_TEST_PLAK, when set, is the plak binary to use instead of building one.
set -eu

tests=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
host=$(CDPATH="" cd -- "$tests/.." && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
bundle=$(CDPATH="" cd -- "${1:?usage: cli.sh FIXTURE_BUNDLE}" && pwd)
node=${PLAK_WASM_NODE:-node}
workerd=${PLAK_WASM_WORKERD:-workerd}

umask 077
work=$(mktemp -d)
host_pid=''
cleanup() {
    [ -z "$host_pid" ] || kill "$host_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -rf -- "$work"
}
trap cleanup EXIT INT TERM

if [ -n "${PLAK_TEST_PLAK:-}" ]; then
    plak=$PLAK_TEST_PLAK
else
    (cd "$root" && cargo build --locked --offline -q -p plak --bin plak)
    plak=${CARGO_TARGET_DIR:-"$root/target"}/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug/plak
fi

run=$work/run
mkdir -p "$run/src" "$run/durable" "$run/web"
cp "$bundle"/*.mjs "$bundle"/*.js "$bundle"/*.wasm "$run/"
cp "$bundle"/src/*.mjs "$run/src/"
cp "$host/local/local-auth.mjs" "$host/local/worker-local.mjs" "$host/local/assets.mjs" "$run/"
cp "$tests/cli.capnp" "$tests/cli-entry.mjs" "$tests/cli-control.mjs" "$tests/runner-harness.mjs" \
    "$tests/line-harness.mjs" "$tests/line-gateway.mjs" "$tests/keys.capnp" "$tests/runner-keys.mjs" \
    "$tests/runner-config.mjs" "$run/"
cp "$root/deploy/cloudflare/runner-link/src/worker.mjs" "$run/relay-worker.mjs"
keys=$("$workerd" test "$run/keys.capnp" "config:keys:keys" 2>&1 | sed -n 's/^RUNNER-KEYS //p')
[ -n "$keys" ] || { echo "runner test keys were not generated" >&2; exit 1; }
"$node" "$run/runner-config.mjs" "$run/cli.capnp" "$keys"

free_port() {
    python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}
token() {
    python3 -c 'import secrets; print(secrets.token_urlsafe(32))'
}

port=$(free_port)
control=$(free_port)
token > "$work/owner-token"
token > "$work/browser-token"
PLAK_LOCAL_ORIGIN=http://127.0.0.1:$port
PLAK_LOCAL_PRINCIPAL=cli@localhost
PLAK_LOCAL_ADMIN_TOKEN=$(cat "$work/owner-token")
PLAK_LOCAL_BROWSER_TOKEN=$(cat "$work/browser-token")
export PLAK_LOCAL_ORIGIN PLAK_LOCAL_PRINCIPAL PLAK_LOCAL_ADMIN_TOKEN PLAK_LOCAL_BROWSER_TOKEN
"$workerd" serve "$run/cli.capnp" -s "http=127.0.0.1:$port" -s "control=127.0.0.1:$control" \
    -d "disk=$run/durable" -d "web=$run/web" >"$work/host.log" 2>&1 &
host_pid=$!

PLAK_CONFIG=$work/config.toml "$node" "$tests/cli.mjs" "$plak" "$PLAK_LOCAL_ORIGIN" \
    "http://127.0.0.1:$control" "$work" "$keys" \
    || { tail -n 60 "$work/host.log" >&2; exit 1; }
# `plak mcp` over stdio against the same host, set up by cli.mjs.
PLAK_CONFIG=$work/config.toml "$node" "$tests/mcp.mjs" "$plak" "http://127.0.0.1:$control" "$work/dot.png" \
    || { tail -n 60 "$work/host.log" >&2; exit 1; }
echo "PASS cloudflare-host plak command line and MCP server"
