#!/bin/sh
# Serve the hosted Plak bundle on this machine under pinned workerd, with its
# Durable Objects' SQLite storage in a local state directory. See README.md,
# "Self-hosted local mode".
set -eu

usage() {
    cat >&2 <<'EOF'
usage: run.sh [--state DIR] [--port PORT] [--bundle DIR | --rebuild] [--web DIR]
              [--gateway PORT --gateway-key-file FILE] [--principal NAME]

  --state DIR              state directory (default $XDG_STATE_HOME/plak-local)
  --port PORT              loopback HTTP port (default 8788)
  --bundle DIR             a bundle built by build.sh (default DIR/bundle, built once)
  --rebuild                rebuild DIR/bundle from this checkout before serving
  --web DIR                web client build to serve after the ingress checks
  --gateway PORT           plak-gateway's loopback TCP port
  --gateway-key-file FILE  the caller key that gateway issued for this host
  --principal NAME         the browser principal (default local@localhost)

PLAK_LOCAL_CODE_MODE_HEAP_MIB, when set, is the host's CODE_MODE_HEAP_MIB:
the heap bounds of Code Mode cells, such as {"javascript": 64, "python": 256}.
EOF
    exit 2
}

local_dir=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
host=$(CDPATH="" cd -- "$local_dir/.." && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)

state=${XDG_STATE_HOME:-"$HOME/.local/state"}/plak-local
port=8788
bundle=''
rebuild=''
web=''
gateway=''
gateway_key_file=''
principal=local@localhost
while [ $# -gt 0 ]; do
    case $1 in
        --state) state=${2:?}; shift 2 ;;
        --port) port=${2:?}; shift 2 ;;
        --bundle) bundle=${2:?}; shift 2 ;;
        --rebuild) rebuild=1; shift ;;
        --web) web=${2:?}; shift 2 ;;
        --gateway) gateway=${2:?}; shift 2 ;;
        --gateway-key-file) gateway_key_file=${2:?}; shift 2 ;;
        --principal) principal=${2:?}; shift 2 ;;
        *) usage ;;
    esac
done

valid_port() {
    case $1 in
        '' | *[!0-9]* | 0*) return 1 ;;
    esac
    [ "$1" -le 65535 ]
}
# Port 80 is the scheme default: URLs drop it, so the origin could not match.
valid_port "$port" && [ "$port" != 80 ] || { echo "run.sh: --port must be a TCP port other than 80" >&2; exit 2; }
if [ -n "$gateway" ] || [ -n "$gateway_key_file" ]; then
    valid_port "$gateway" && [ -r "$gateway_key_file" ] || {
        echo "run.sh: --gateway takes a port and needs a readable --gateway-key-file" >&2
        exit 2
    }
fi
[ -z "$bundle" ] || [ -z "$rebuild" ] || usage

worker_version=$(awk '$1 == "workerd" { print $2; exit }' "$root/tools/gate/dev-tools.pins")
workerd=${PLAK_WASM_WORKERD:-workerd}
[ "$("$workerd" --version 2>/dev/null)" = "workerd $worker_version" ] || {
    echo "run.sh: workerd $worker_version is required; run just dev-tools install" >&2
    exit 2
}

umask 077
mkdir -p "$state/durable"
state=$(CDPATH="" cd -- "$state" && pwd)

# One host per state directory. The lock is a symlink naming this process,
# which becomes workerd below; a lock whose process is gone is stale.
lock=$state/lock
take_lock() {
    ln -s "$$" "$lock" 2>/dev/null && return 0
    holder=$(readlink "$lock" 2>/dev/null) || return 1
    if [ -n "$holder" ] && kill -0 "$holder" 2>/dev/null; then
        echo "run.sh: $state is in use by process $holder; stop it first (or remove $lock if that is not a plak-local host)" >&2
        exit 3
    fi
    rm -f "$lock"
    ln -s "$$" "$lock" 2>/dev/null
}
take_lock || { echo "run.sh: could not lock $state" >&2; exit 3; }
if [ -z "$bundle" ]; then
    bundle=$state/bundle
    if [ -n "$rebuild" ] || [ ! -f "$bundle/worker.mjs" ]; then
        sh "$host/build.sh" "$bundle"
    fi
fi
bundle=$(CDPATH="" cd -- "$bundle" && pwd)
[ -f "$bundle/worker.mjs" ] && [ -f "$bundle/plakd_cloudflare_bg.wasm" ] || {
    echo "run.sh: $bundle is not a built host bundle" >&2
    exit 2
}
if [ -z "$web" ]; then
    web=$state/web-empty
    mkdir -p "$web"
fi
web=$(CDPATH="" cd -- "$web" && pwd)

# A fresh copy of the bundle and this configuration for each start; the
# Durable Object state stays in $state/durable across starts and rebuilds.
run=$state/run
rm -rf "$run"
mkdir -p "$run/src"
cp "$bundle"/*.mjs "$bundle"/*.js "$bundle"/*.wasm "$run/"
cp "$bundle"/src/*.mjs "$run/src/"
cp "$local_dir/plak-local.capnp" "$local_dir/assets.mjs" "$local_dir/local-auth.mjs" \
    "$local_dir/worker-local.mjs" "$run/"
cp "$root/deploy/cloudflare/runner-link/src/worker.mjs" "$run/relay-worker.mjs"

# The owner token authorizes /admin; the browser token signs a browser in.
# Both are 0600 files in the state directory, created once.
secret() {
    if [ ! -s "$state/$1" ]; then
        python3 -c 'import secrets; print(secrets.token_urlsafe(32))' > "$state/$1.tmp"
        mv "$state/$1.tmp" "$state/$1"
    fi
    cat "$state/$1"
}

PLAK_LOCAL_ORIGIN=http://127.0.0.1:$port
PLAK_LOCAL_PRINCIPAL=$principal
PLAK_LOCAL_ADMIN_TOKEN=$(secret owner-token)
PLAK_LOCAL_BROWSER_TOKEN=$(secret browser-token)
export PLAK_LOCAL_ORIGIN PLAK_LOCAL_PRINCIPAL PLAK_LOCAL_ADMIN_TOKEN PLAK_LOCAL_BROWSER_TOKEN
if [ -n "$gateway" ]; then
    PLAK_LOCAL_GATEWAY_KEY=$(cat "$gateway_key_file")
    export PLAK_LOCAL_GATEWAY_KEY
else
    # Without a gateway, Home reports it unconfigured and lines do not admit.
    unset PLAK_LOCAL_GATEWAY_KEY
    gateway=7878
fi

echo "plak-local: serving $PLAK_LOCAL_ORIGIN with state in $state" >&2
echo "plak-local: sign this browser in at $PLAK_LOCAL_ORIGIN/?token=$PLAK_LOCAL_BROWSER_TOKEN" >&2
exec "$workerd" serve "$run/plak-local.capnp" \
    -s "http=127.0.0.1:$port" \
    -d "disk=$state/durable" \
    -d "web=$web" \
    -e "gateway=127.0.0.1:$gateway"
