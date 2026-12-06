#!/bin/sh
set -eu

host=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
cd "$root"
bash tools/gate/dev-tools.sh check-cloudflare
worker_version=$(awk '$1 == "workerd" { print $2; exit }' tools/gate/dev-tools.pins)
for file in "$host/wrangler.template.toml" "$host/tests/smoke.capnp" "$host/tests/ingress.capnp"; do
    if ! grep -Eq "^ *compatibility(_d|D)ate = \"$worker_version\"[,]?$" "$file"; then
        printf '%s: compatibility date must match the workerd pin (%s)\n' "$file" "$worker_version" >&2
        exit 2
    fi
done

sh "$host/tests/ingress.sh"

bundle=$(mktemp -d)
trap 'rm -rf -- "$bundle"' EXIT
sh "$host/build.sh" "$bundle"
cp "$host/tests/smoke.mjs" "$host/tests/smoke.capnp" "$root/bin/plakd/src/web/socket/fixtures/wire-native-v14.json" "$bundle/"
mkdir "$bundle/durable"
for stage in initial reopen newer treeCreate treeSpawn treeMail treeWait treeInterrupt treeClose wire; do
    workerd test -d "disk=$bundle/durable" "$bundle/smoke.capnp" "config:host:$stage"
done
