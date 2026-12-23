#!/bin/sh
set -eu

host=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH="" cd -- "$host/../../.." && pwd)
bundle=${1:?}
cd "$root"

bindgen_version=$(awk '$1 == "wasm-bindgen-cli" { print $2 }' tools/gate/dev-tools.pins)
[ -n "$bindgen_version" ] && [ "$(wasm-bindgen --version)" = "wasm-bindgen $bindgen_version" ] || {
    printf 'wasm-bindgen %s is required\n' "$bindgen_version" >&2
    exit 2
}

triple=wasm32-unknown-unknown
. tools/gate/wasm-clang.sh
plak_wasm_clang
if [ "$(uname -s)" = Darwin ]; then
    AR_wasm32_unknown_unknown=$(bash tools/gate/dev-tools.sh check-wasm-clang)
    export AR_wasm32_unknown_unknown
fi
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
# A release-flavored build (what deploy.py ships) optimizes the module for
# size to fit the platform's limit; any other build (the offline workerd
# smoke and harness runs, which have no size cap) keeps the faster thin-LTO
# `release` profile and skips wasm-opt.
if [ "${PLAK_HOSTED_FLAVOR:-}" = release ]; then
    opt=$(awk '$1 == "wasm-opt" { print $2; exit }' tools/gate/dev-tools.pins)
    [ "$(wasm-opt --version | awk '{print $3}')" = "$opt" ] || { echo "wasm-opt $opt required" >&2; exit 2; }
    unset PLAK_CLOUDFLARE_FEATURES
    profile=wasm-release
else
    profile=release
fi
cargo rustc --locked -p plakd-cloudflare --lib --target "$triple" --target-dir "$target_dir" --profile "$profile" \
    ${PLAK_CLOUDFLARE_FEATURES:+--features "$PLAK_CLOUDFLARE_FEATURES"} -- -D warnings
wasm-bindgen --target web --omit-default-module-path --out-dir "$bundle" \
    "$target_dir/$triple/$profile/plakd_cloudflare.wasm"
if [ "$profile" = wasm-release ]; then
    wasm-opt -Oz --all-features "$bundle/plakd_cloudflare_bg.wasm" \
        -o "$bundle/plakd_cloudflare_bg.wasm"
fi
cp "$host/worker.mjs" "$host/adapters.mjs" "$host/gateway.mjs" "$bundle/"
mkdir "$bundle/src"
cp "$host/src/ingress.mjs" "$host/src/access.mjs" "$host/src/home.mjs" "$bundle/src/"
