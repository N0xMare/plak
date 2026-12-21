#!/bin/sh
set -eu
host=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
python3 "$host/check-config.py" "${PLAK_CLOUDFLARE_CONFIG:-"$host/wrangler.template.toml"}"
exec python3 "$host/bundle.py" build "${1:-"$host/target/worker"}"
