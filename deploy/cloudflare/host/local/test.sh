#!/bin/sh
# Offline test of the self-hosted local host: boots `run.sh` on a temporary
# state directory with a real loopback plak-gateway, checks HTTP and
# WebSocket readiness, browser sign-in and refusals, writes Home settings,
# checks that a second host on the same state is refused, restarts workerd,
# and proves the settings and the Home identity persisted in SQLite across the
# restart.
#
# usage: test.sh [BUNDLE]   (builds a bundle when none is given)
# PLAK_LOCAL_TEST_GATEWAY=skip runs without the gateway. PLAK_TEST_BINARY, when
# set, is the plak-gateway to use instead of building one.
set -eu

local_dir=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
host=$(CDPATH="" cd -- "$local_dir/.." && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
node=${PLAK_WASM_NODE:-node}

# Resolve to a physical path (macOS /var -> /private/var causes plak-gateway to
# refuse secrets below a symlink), falling back to /tmp when the physical path
# is too long for Darwin's 104-byte Unix socket limit on gateway.sock.
work=$(mktemp -d)
work=$(CDPATH="" cd -- "$work" && pwd -P)
if [ "${#work}" -gt 65 ] && [ -d /tmp ]; then
    rmdir "$work"
    work=$(mktemp -d /tmp/plak-local.XXXXXX)
    work=$(CDPATH="" cd -- "$work" && pwd -P)
fi
host_pid=''
gateway_pid=''
cleanup() {
    [ -z "$host_pid" ] || kill "$host_pid" 2>/dev/null || true
    [ -z "$gateway_pid" ] || kill "$gateway_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -rf -- "$work"
}
trap cleanup EXIT INT TERM

bundle=${1:-}
if [ -z "$bundle" ]; then
    bundle=$work/bundle
    sh "$host/build.sh" "$bundle"
fi

free_port() {
    python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

until_ready() {
    # $1: what, $2: pid that must stay alive, rest: command that succeeds once ready
    what=$1 pid=$2
    shift 2
    tries=0
    until "$@" >/dev/null 2>&1; do
        kill -0 "$pid" 2>/dev/null || { echo "$what exited during startup" >&2; return 1; }
        tries=$((tries + 1))
        [ "$tries" -lt 300 ] || { echo "$what did not become ready" >&2; return 1; }
        sleep 0.1
    done
}

answers() {
    python3 - "$1" <<'PY'
import sys, urllib.request, urllib.error
try:
    urllib.request.urlopen(sys.argv[1], timeout=2)
except urllib.error.HTTPError:
    pass
PY
}

# The gateway arguments, if any, are this script's positional parameters, so a
# path with spaces stays one argument.
set --
if [ "${PLAK_LOCAL_TEST_GATEWAY:-}" != skip ]; then
    if [ -n "${PLAK_TEST_BINARY:-}" ]; then
        gateway_bin=$PLAK_TEST_BINARY
    else
        (cd "$root" && cargo build --locked --offline -q -p plak-gateway --bin plak-gateway)
        gateway_bin=${CARGO_TARGET_DIR:-"$root/target"}/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug/plak-gateway
    fi
    gateway_port=$(free_port)
    mkdir -m 700 "$work/gateway" "$work/gateway/home"
    gateway_home="HOME=$work/gateway"
    gateway_plak="PLAK_HOME=$work/gateway/home"
    gateway_state="XDG_STATE_HOME=$work/gateway/state"
    env "$gateway_home" "$gateway_plak" "$gateway_state" \
        "$gateway_bin" init --tcp "127.0.0.1:$gateway_port" >/dev/null
    # `env` execs the gateway, so this PID is the gateway's own.
    env "$gateway_home" "$gateway_plak" "$gateway_state" \
        "$gateway_bin" serve >"$work/gateway.log" 2>&1 &
    gateway_pid=$!
    until_ready plak-gateway "$gateway_pid" python3 -c \
        "import socket; socket.create_connection(('127.0.0.1', $gateway_port), 1)"
    env "$gateway_home" "$gateway_plak" "$gateway_state" \
        "$gateway_bin" caller add local-host --source 127.0.0.1/32 --relay anthropic \
        --key-out "$work/gateway/caller-key" >/dev/null
    set -- --gateway "$gateway_port" --gateway-key-file "$work/gateway/caller-key"
fi

port=$(free_port)
origin=http://127.0.0.1:$port
state=$work/state
start() {
    sh "$local_dir/run.sh" --state "$state" --port "$port" --bundle "$bundle" "$@" \
        >>"$work/host.log" 2>&1 &
    host_pid=$!
    until_ready "local host" "$host_pid" answers "$origin/api/settings"
}
stop() {
    kill "$host_pid"
    wait "$host_pid" 2>/dev/null || true
    host_pid=''
}

start "$@" || { cat "$work/host.log" >&2; exit 1; }
grep -q 'browser-token' "$work/host.log"
if grep -qFf "$state/browser-token" "$work/host.log"; then
    echo "run.sh logged the browser token" >&2
    exit 1
fi
"$node" "$local_dir/test.mjs" seed "$origin" "$state" "$work/record.json" \
    || { cat "$work/host.log" >&2; exit 1; }
if [ $# -gt 0 ]; then
    grep -q '"gateway":"reachable"' "$work/record.json" \
        || { echo "the local gateway was not reachable through the host" >&2; exit 1; }
fi

# A second host on the same state directory is refused before it touches it.
second=$(free_port)
if sh "$local_dir/run.sh" --state "$state" --port "$second" --bundle "$bundle" >"$work/second.log" 2>&1; then
    echo "a second host started on a state directory in use" >&2
    exit 1
fi
grep -q "state directory is in use" "$work/second.log" \
    || { cat "$work/second.log" >&2; echo "the second host was not refused by the lock" >&2; exit 1; }
kill -0 "$host_pid" || { echo "the first host did not survive the refused second start" >&2; exit 1; }
answers "$origin/api/settings" || { echo "the first host stopped answering" >&2; exit 1; }
echo "PASS local lock: a second host on $state is refused"
stop

# The objects' SQLite files are on disk, and nothing else holds the state.
find "$state/durable" -type f -name '*.sqlite' | grep -q . \
    || { echo "no Durable Object SQLite files under $state/durable" >&2; exit 1; }

start "$@" || { cat "$work/host.log" >&2; exit 1; }
"$node" "$local_dir/test.mjs" verify "$origin" "$state" "$work/record.json" \
    || { cat "$work/host.log" >&2; exit 1; }
stop
echo "PASS cloudflare-host local self-hosted persistence"
